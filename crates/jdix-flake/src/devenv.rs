//! Development environments for `print-dev-env` and `develop`.
//!
//! stdenv setup runs once per shell derivation in mise-pkg's sandbox. Its
//! variables and functions are relocated to host paths and kept, in the
//! JSON form `print-dev-env --json` prints, beside the relocated inputs.
//! Later calls reuse that record, so shell activation (direnv) never runs
//! package code.
use crate::failure::Failure;
use crate::flakeref::{FlakeRef, Installable};
use crate::narinfos::Narinfos;
use crate::projects::Usage;
use crate::realise::{
    EARLIER, Evaluation, FINISHED, Local, MARKER, Marker, Missing, Prefix, RECEIPT, Runtime,
    Session, Shared,
};
use crate::source::Flake;
use crate::{Error, Result, store};
use jdix_core::progress::Task;
use jdix_nix_build::{
    DevEnvironment, DevShellPlan, DevShellReceipt, Installable as Select, ShellVariable,
    check_sandbox,
};
use jdix_nix_eval::verified::FlakeClosure;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Variables the script leaves out, as upstream does: the shell sets them.
const NOT_IN_SCRIPT: &[&str] = &[
    "HOME",
    "NIX_BUILD_TOP",
    "NIX_ENFORCE_PURITY",
    "NIX_LOG_FD",
    "TEMP",
    "TEMPDIR",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
];

/// Variables setup's shell has only because it ran in mise-pkg's sandbox.
const SANDBOX_ONLY: &[&str] = &[
    "HOSTNAME",
    "NIX_ATTRS_JSON_FILE",
    "NIX_ATTRS_SH_FILE",
    "NIX_SSL_CERT_FILE",
    "OPTIND",
    "PWD",
    "SHLVL",
    "SSL_CERT_FILE",
];

/// Setup's directory in a record, whichever one a platform's sandbox gave it.
const BUILD_DIR: &str = "/build";

/// Values the sandbox and Bash give code-bearing names in every capture.
/// They name no code, so a data-only shell keeps them.
const INERT: &[(&str, &str)] = &[
    ("HOME", BUILD_DIR),
    ("HOME", "/homeless-shelter"),
    ("PS4", "+ "),
];

/// Bash's own variables that no assignment changes. They describe a shell,
/// so no other program gets them from a capture.
const READ_ONLY: &[&str] = &[
    "BASHOPTS",
    "BASH_VERSINFO",
    "EUID",
    "PPID",
    "SHELLOPTS",
    "UID",
];

/// The store directory in a capture. Nothing of a shell on Linux is there.
const LOGICAL_STORE: &str = "/nix/store";

/// How long [Captured::place_store] can make a variable. Linux gives a program
/// none of 128 KiB or more.
const MAX_SEARCH_PATH: usize = 64 << 10;

/// Whether a shell can have a variable of this name. No other name can end up
/// in a capture, and none may end up in a script.
fn is_variable_name(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
}

/// Not passed on before trust on macOS. nixpkgs sets the first two in every shell. Its
/// compiler has defaults.
const APPLE_TOOLS: [&str; 6] = [
    "DEVELOPER_DIR",
    "SDKROOT",
    "TOOLCHAINS",
    "COMPILER_PATH",
    "CCC_OVERRIDE_OPTIONS",
    "CFFIXED_USER_HOME",
];

/// Whether a captured variable makes a shell or another program run code
/// its value chooses (see [jdix_core::is_code_bearing] and [APPLE_TOOLS]). One that is not
/// exported still counts: it can set a prompt, and it replaces the value of
/// a variable the caller already exports. There only the exact uppercase
/// name does anything, so stdenv's own `env` array is not `ENV`, except for
/// the lowercase names that hooks and prompt tools read in the shell itself.
fn code_bearing(name: &str, var: &Value) -> bool {
    if cfg!(target_os = "macos") && APPLE_TOOLS.contains(&name) {
        return true;
    }
    var["value"]
        .as_str()
        .map_or(jdix_core::is_code_bearing(name), |value| {
            jdix_core::carries_code(name, value)
        })
        && (var["type"] == "exported"
            || !name.bytes().any(|b| b.is_ascii_lowercase())
            || name.ends_with("_functions")
            || name.starts_with("starship_")
            || name.starts_with('_'))
        && !INERT
            .iter()
            .any(|(inert, value)| *inert == name && var["value"] == *value)
}

/// Whether a captured variable steers jdix, mise, Nix or Go (see
/// [jdix_core::steers]). One that is not exported counts as in
/// [code_bearing], and proxies are read in lowercase too.
///
/// An ordinary value counts as well when it has a path of the shell's own
/// `outputs`: that becomes one below the current directory, whose name can
/// then mean something else.
///
/// A `NIX_STORE` that isn't exported is for the shell itself, as jdix's own is.
/// Programs get none then: see [Captured::hides_store].
fn steering(name: &str, var: &Value, outputs: &BTreeMap<String, String>) -> bool {
    let is_final = |value: &str| !outputs.values().any(|path| value.contains(path.as_str()));
    var["value"]
        .as_str()
        .filter(|value| is_final(value))
        .map_or(jdix_core::is_steering(name), |value| {
            jdix_core::steers(name, value)
        })
        && (var["type"] == "exported"
            || (!name.bytes().any(|b| b.is_ascii_lowercase()) && name != "NIX_STORE")
            || name.ends_with("_proxy"))
}

/// A captured environment and where its inputs live.
#[derive(Serialize, Deserialize)]
pub struct Captured {
    /// `{"bashFunctions":…,"variables":…}`, with host paths for inputs and
    /// logical store paths for the shell's own outputs.
    pub env: Value,
    /// Output name to logical store path.
    pub outputs: BTreeMap<String, String>,
    /// The kept prefix id.
    pub prefix: String,
    /// Where this capture came from. Not kept with the record: the same
    /// shell can come from more than one checkout.
    #[serde(skip)]
    pub origin: Option<Origin>,
}

/// How a capture is kept. jdix 1.4 and earlier read and wrote only the capture
/// itself.
#[derive(Serialize, Deserialize)]
struct Kept<C> {
    #[serde(flatten)]
    captured: C,
    /// The [jdix_relocate::TRANSFORM_VERSION] that made the prefix, or zero in
    /// a record from before this field.
    #[serde(default)]
    transform_version: u32,
    /// When this version could not make a new capture last, in seconds since 1970, and
    /// no check had failed. jdix 1.7.0 has another field, which says neither of the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unavailable: Option<u64>,
}

/// Whether this version can use the kept `record` as a capture.
pub(crate) fn is_capture(record: Value) -> bool {
    serde_json::from_value::<Kept<Captured>>(record).is_ok()
}

/// How long an outdated capture is used before the next attempt to replace it,
/// which can take a build.
const RETRY_SECS: u64 = 3600;

/// The flake and attribute a capture was requested for, which a hook grant
/// names.
#[derive(Clone, Debug)]
pub struct Origin {
    /// The project root: the Git worktree or the flake directory.
    pub root: PathBuf,
    /// The flake's directory below `root`, slash-separated, or `.`.
    pub flake: String,
    /// The attribute the evaluator selected, such as
    /// `devShells.x86_64-linux.default`.
    pub attribute: String,
}

impl Captured {
    /// The prefix directory, which also holds profile targets.
    pub fn dir(&self, root: &Path) -> PathBuf {
        root.join(&self.prefix)
    }

    /// The entries of one part of [Self::env] by name, whatever order it has them in:
    /// a crate of the program can enable serde_json's `preserve_order`.
    fn sorted(&self, part: &str) -> BTreeMap<&String, &Value> {
        self.env[part].as_object().into_iter().flatten().collect()
    }

    /// Names of the variables that carry code, sorted (see
    /// [jdix_core::is_code_bearing]).
    pub fn code_bearing(&self) -> Vec<&str> {
        self.sorted("variables")
            .into_iter()
            .filter(|&(name, var)| code_bearing(name, var))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Names of the variables that steer jdix, mise, Nix or Go, sorted (see
    /// [jdix_core::steers]).
    pub fn steering(&self) -> Vec<&str> {
        self.sorted("variables")
            .into_iter()
            .filter(|&(name, var)| steering(name, var, &self.outputs))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Remove the variables that carry code or steer jdix, mise, Nix or Go,
    /// except those in `accepted`, and return the names removed, sorted.
    ///
    /// The Bash functions are removed too, except `<name>` for an accepted
    /// `BASH_FUNC_<name>`, and so are `SHELL`, `BASH` and `XDG_DATA_DIRS`.
    /// `SHELL` and `BASH` name the shell's own Bash, which `jdix dev` and mise
    /// start. Shells load completions from `XDG_DATA_DIRS`. None of these is
    /// returned, since stdenv sets them in most shells.
    ///
    /// A caller that applies or prints the shell without running its approved
    /// hook does this first, whatever form it uses. `accepted` holds the
    /// user's `env:<VAR>` grants, never names a project chose.
    pub fn data_only(&mut self, accepted: &[&str]) -> Vec<String> {
        let mut removed: Vec<String> = self
            .code_bearing()
            .into_iter()
            .chain(self.steering())
            .filter(|name| !accepted.iter().any(|n| n.eq_ignore_ascii_case(name)))
            .map(str::to_owned)
            .collect();
        removed.sort();
        if let Some(vars) = self.env["variables"].as_object_mut() {
            for name in &removed {
                vars.remove(name);
            }
            for name in ["BASH", "SHELL", "XDG_DATA_DIRS"] {
                if !accepted.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                    vars.remove(name);
                }
            }
        }
        if let Some(functions) = self.env["bashFunctions"].as_object_mut() {
            functions.retain(|name, _| {
                accepted
                    .iter()
                    .any(|n| n.strip_prefix("BASH_FUNC_") == Some(name))
            });
        }
        removed
    }

    /// The `--json` document. Keys are sorted, as upstream prints them.
    pub fn json(&self) -> String {
        let mut env = self.env.clone();
        env.sort_all_objects();
        env.to_string()
    }

    /// The Bash script, with outputs under `$PWD/outputs`. It ends by
    /// running the shell hook, as upstream's does.
    pub fn script(&self, cwd: &Path) -> String {
        self.script_with(cwd, true)
    }

    /// The Bash script, running the shell hook only when `hook` is set.
    /// Without the hook, nothing in it runs package code: its commands run
    /// before the captured `PATH` and functions are in place, and it leaves
    /// the caller's integer variables alone, since Bash evaluates what they
    /// are set to. It still sets every other captured variable and function:
    /// call [Self::data_only] first to leave out those that carry code or
    /// steer the user's tools.
    pub fn script_with(&self, cwd: &Path, hook: bool) -> String {
        let mut out = String::from("unset shellHook\nPATH=${PATH:-}\nnix_saved_PATH=\"$PATH\"\n");
        // Without a value to put before it, the caller's stays as it is.
        let data_dirs = hook || self.env["variables"]["XDG_DATA_DIRS"].is_object();
        if data_dirs {
            out += "XDG_DATA_DIRS=${XDG_DATA_DIRS:-}\nnix_saved_XDG_DATA_DIRS=\"$XDG_DATA_DIRS\"\n";
        }
        // The caller's own `mktemp`, as it was before any of this.
        out += "export NIX_BUILD_TOP=\"$(command mktemp -d -t nix-shell.XXXXXX)\"\n";
        for name in ["TMP", "TMPDIR", "TEMP", "TEMPDIR"] {
            out += &format!("export {name}=\"$NIX_BUILD_TOP\"\n");
        }
        let local = |text: &str| self.local(cwd, text);
        for (name, var) in self.sorted("variables") {
            if NOT_IN_SCRIPT.contains(&name.as_str())
                || READ_ONLY.contains(&name.as_str())
                || !is_variable_name(name)
                || (!hook && name == "shellHook")
            {
                continue;
            }
            // Bash before 4 has no associative arrays and evaluates the keys
            // as numbers, so it leaves them out. `BASH_VERSINFO` is
            // read-only in every Bash.
            let associative = var["type"] == "associative";
            if associative {
                out += "if [[ ${BASH_VERSINFO[0]} -ge 4 ]]; then\n";
            }
            // An integer turns the empty string into a number, whichever
            // Bash this is and however the variable became one. Then it
            // gets its own value back. `printf` only fails for a
            // read-only one, where an assignment would end the script.
            if !hook {
                out += &format!(
                    "nix_saved_value=${{{name}-}}\nif builtin printf -v {name} %s '' 2>/dev/null; then\nif [[ -n ${name} ]]; then {name}=$nix_saved_value; else\n"
                );
            }
            match (var["type"].as_str(), &var["value"]) {
                (Some("exported"), Value::String(v)) => {
                    out += &format!("{name}={}\nexport {name}\n", quote(&local(v)));
                }
                (Some("var"), Value::String(v)) => {
                    out += &format!("{name}={}\n", quote(&local(v)));
                    if name == "NIX_STORE" {
                        out += "export -n NIX_STORE\n";
                    }
                }
                (Some("array"), Value::Array(items)) => {
                    out += &format!("declare -a {name}=(");
                    for item in items {
                        out += &quote(&local(item.as_str().unwrap_or_default()));
                        out += " ";
                    }
                    out += ")\n";
                }
                (Some("associative"), Value::Object(items)) => {
                    out += &format!("declare -A {name}=(");
                    for (key, item) in items.iter().collect::<BTreeMap<_, _>>() {
                        out += &format!(
                            "[{}]={} ",
                            quote(key),
                            quote(&local(item.as_str().unwrap_or_default()))
                        );
                    }
                    out += ")\n";
                }
                _ if hook && !associative => {}
                // Something has to follow the check above.
                _ => out += ":\n",
            }
            if !hook {
                out += "fi; fi\n";
            }
            if associative {
                out += "fi\n";
            }
        }
        if !hook {
            out += "unset nix_saved_value\n";
        }
        out += "PATH=\"$PATH${nix_saved_PATH:+:$nix_saved_PATH}\"\n";
        if data_dirs {
            out += "XDG_DATA_DIRS=\"$XDG_DATA_DIRS${nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}\"\n";
        }
        // Without the hook, a function called `builtin` is left out: the
        // script, and much shell integration, relies on that command to get
        // past functions.
        let functions: Vec<_> = self
            .sorted("bashFunctions")
            .into_iter()
            .filter(|(name, _)| hook || *name != "builtin")
            .collect();
        if !functions.is_empty() {
            // Setup may have parsed its functions with `extglob`, which
            // only adds syntax. Parse them all as one group with it on.
            // The group puts the caller's setting back before it defines
            // any of them, so no function can stand in for `shopt`.
            out += "if builtin shopt -q extglob; then nix_saved_extglob=1; else nix_saved_extglob=; builtin shopt -s extglob; fi\n";
            out += "{\n[[ -n $nix_saved_extglob ]] || builtin shopt -u extglob\n";
            if hook {
                out += "unset nix_saved_extglob\n";
            } else {
                // Without the hook, no captured function may reach the Bash
                // processes started from here. Bash exports a function that
                // replaces an exported one, and any defined under `set -a`.
                // From here on the variable is set if `-a` was on, to how to
                // turn it back on.
                out += "case $- in\n*a*)\nbuiltin set +a\nnix_saved_extglob=posix\n";
                out +=
                    "[[ $(\\builtin type -t builtin) != builtin ]] || nix_saved_extglob=builtin\n";
                out += ";;\n*) unset nix_saved_extglob ;;\nesac\n";
                out += "builtin unset -f --";
                for (name, _) in &functions {
                    out += &format!(" {}", quote(name));
                }
                out += "\n";
            }
            for (name, body) in functions {
                // `then ()` is not Bash, but `function then ()` is.
                let keyword = if bare_function_name(name) {
                    ""
                } else {
                    "function "
                };
                let body = self.local_code(cwd, body.as_str().unwrap_or_default());
                out += &format!("{keyword}{name} ()\n{{\n{body}}}\n");
            }
            if !hook {
                // Nothing here may call a captured function, or a caller's
                // that calls one. `builtin` is safe unless the caller has a
                // function of that name. Then use POSIX mode, which
                // finds these builtins first, as in the `exec` line of
                // `jdix x`. Leaving that mode keeps `inherit_errexit` on,
                // and in a script turns `expand_aliases` off.
                out += "if [[ ${nix_saved_extglob-} == builtin ]]; then\n\\builtin set -a\n\\builtin unset nix_saved_extglob\n";
                out += "elif [[ -n ${nix_saved_extglob-} && -o posix ]]; then\n\\set -a\n\\unset nix_saved_extglob\n";
                out += "elif [[ -n ${nix_saved_extglob-} ]]; then\nPOSIXLY_CORRECT=1\n\\set -a\n\\unset nix_saved_extglob POSIXLY_CORRECT\nfi\n";
            }
            out += "}\n";
        }
        if hook {
            out += "eval \"${shellHook:-}\"\n";
        }
        out
    }

    /// The shell's own outputs under `$PWD/outputs`, as the script has them.
    fn local(&self, cwd: &Path, text: &str) -> String {
        let mut text = text.to_owned();
        for (name, logical) in &self.outputs {
            let host = cwd.join("outputs").join(name);
            text = text.replace(logical.as_str(), &host.display().to_string());
        }
        text
    }

    /// [Self::local] for a function body, which is code: a host path that
    /// Bash would read differently is quoted for where it lands.
    fn local_code(&self, cwd: &Path, code: &str) -> String {
        let mut code = code.to_owned();
        for (name, logical) in &self.outputs {
            let host = cwd.join("outputs").join(name).display().to_string();
            code = if host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._+,:@%-".contains(&b))
            {
                code.replace(logical.as_str(), &host)
            } else {
                place(&code, logical, &host)
            };
        }
        code
    }

    /// Exported variables the script sets, in name order, for shells other
    /// than Bash. `PATH` and `XDG_DATA_DIRS` hold only the shell's entries;
    /// the caller appends the current value.
    pub fn exported(&self, cwd: &Path) -> Vec<(String, String)> {
        self.sorted("variables")
            .into_iter()
            .filter(|(name, _)| !NOT_IN_SCRIPT.contains(&name.as_str()) && is_variable_name(name))
            .filter_map(|(name, var)| match (var["type"].as_str(), &var["value"]) {
                (Some("exported"), Value::String(v)) => Some((name.clone(), self.local(cwd, v))),
                _ => None,
            })
            .collect()
    }

    /// The environment of a program started in this shell from one that has
    /// `caller`, without a Bash that loads it: what [Self::script_with]
    /// without the hook would leave exported, except for functions. Call
    /// [Self::data_only] first. `temporary` is the program's own directory
    /// for temporary files.
    pub fn environment(
        &self,
        cwd: &Path,
        caller: impl IntoIterator<Item = (OsString, OsString)>,
        temporary: &Path,
    ) -> BTreeMap<OsString, OsString> {
        let mut env: BTreeMap<OsString, OsString> = caller.into_iter().collect();
        for name in ["NIX_BUILD_TOP", "TMP", "TMPDIR", "TEMP", "TEMPDIR"] {
            env.insert(name.into(), temporary.into());
        }
        env.remove(OsStr::new("shellHook"));
        if self.hides_store() {
            env.remove(OsStr::new("NIX_STORE"));
        }
        for (name, var) in self.env["variables"].as_object().into_iter().flatten() {
            if NOT_IN_SCRIPT.contains(&name.as_str())
                || READ_ONLY.contains(&name.as_str())
                || !is_variable_name(name)
                || name == "shellHook"
            {
                continue;
            }
            let key = OsStr::new(name);
            // One that is not exported replaces what the caller exports, and
            // an array cannot be exported at all.
            let exported = var["type"] == "exported";
            match &var["value"] {
                Value::String(value) if exported || env.contains_key(key) => {
                    let mut value = OsString::from(self.local(cwd, value));
                    if ["PATH", "XDG_DATA_DIRS"].contains(&name.as_str())
                        && let Some(old) = env.get(key).filter(|old| !old.is_empty())
                    {
                        if !value.is_empty() {
                            value.push(":");
                        }
                        value.push(old);
                    }
                    env.insert(key.into(), value);
                }
                Value::Array(_) | Value::Object(_) => {
                    env.remove(key);
                }
                _ => {}
            }
        }
        env
    }

    /// Say where the shell's libraries are, and only to the shell itself.
    ///
    /// nixpkgs' linker wrapper records a library's directory in a program only
    /// if it is below `NIX_STORE`, or if there is no such variable. With the
    /// logical directory it records none, and the program doesn't start. Setup's
    /// functions, such as `patchShebangs`, need the directory that holds the
    /// inputs. Exported, that one would become the store directory of any Nix
    /// started from the shell, so programs get no `NIX_STORE`.
    ///
    /// Without it, the wrapper also records the directories that the user names,
    /// such as `/usr/lib`, and in the order of the command. So name the shell's
    /// own ones first, or a program could get another C library than the one its
    /// loader belongs to.
    ///
    /// Done on opening, so that it also holds for a capture by an earlier
    /// jdix, and the kept record stays as that one reads it. A shell with a
    /// value of its own keeps it.
    ///
    /// `root` has no links in it. If the root was moved and a link left behind,
    /// an earlier capture still names it by the link.
    fn place_store(&mut self, root: &Path) {
        let same = |dir: &&Path| dir.canonicalize().is_ok_and(|dir| dir == root);
        let named = self.env["variables"]["stdenv"]["value"].as_str();
        let named = named.and_then(|path| Path::new(path).ancestors().find(same));
        let (named, root) = (named.unwrap_or(root).to_owned(), root);
        let var = self.env.pointer_mut("/variables/NIX_STORE");
        let Some(var) = var.filter(|var| var["type"] == "exported") else {
            return;
        };
        if var["value"] == LOGICAL_STORE {
            *var = json!({ "type": "var", "value": named.display().to_string() });
        } else {
            // A capture on macOS names its prefix. Programs there refer to each
            // library by its path, so they need no search path.
            let value = var["value"].as_str();
            let below = value.and_then(|value| Path::new(value).strip_prefix(&named).ok());
            // `<prefix>/r`. Any other path is one that the project chose.
            if below.is_some_and(|below| below.components().count() == 2 && below.ends_with("r")) {
                var["type"] = "var".into();
            }
            return;
        }
        let Some(vars) = self.env["variables"].as_object_mut() else {
            return;
        };
        if vars.keys().any(|n| n.starts_with("NIX_DONT_SET_RPATH")) {
            return;
        }
        for role in ["", "_FOR_BUILD", "_FOR_TARGET"] {
            let text = |name: &str| vars.get(&format!("{name}{role}"))?["value"].as_str();
            let Some(flags) = text("NIX_LDFLAGS") else {
                continue;
            };
            // What the compiler and the linker wrapper add by themselves.
            let mut all = flags.to_owned();
            for (tool, file) in [("NIX_CC", "cc-ldflags"), ("NIX_BINTOOLS", "libc-ldflags")] {
                let more = text(tool).and_then(|tool| wrapper_flags(root, tool, file));
                all.extend([" ", &more.unwrap_or_default()]);
            }
            let mut flags = flags.to_owned();
            let mut seen = BTreeSet::new();
            for dir in all.split_whitespace().filter_map(|f| f.strip_prefix("-L")) {
                if Path::new(dir).starts_with(&named)
                    && seen.insert(dir)
                    && flags.len() + dir.len() < MAX_SEARCH_PATH
                {
                    flags += &format!(" -rpath {dir}");
                }
            }
            vars[&format!("NIX_LDFLAGS{role}")]["value"] = flags.into();
        }
    }

    /// Whether programs must not get the caller's `NIX_STORE` either, for
    /// example from a shell around this one.
    pub fn hides_store(&self) -> bool {
        self.env["variables"]["NIX_STORE"]["type"] == "var"
    }

    /// The `shellHook` text, when the shell has one.
    pub fn shell_hook(&self) -> Option<&str> {
        self.env["variables"]["shellHook"]["value"]
            .as_str()
            .filter(|hook| !hook.is_empty())
    }

    /// The host path of the shell's Bash, for `develop`. The flake chose it,
    /// so [Self::data_only] leaves it out.
    pub fn bash(&self) -> Option<PathBuf> {
        let value = self.env["variables"]["BASH"]["value"].as_str()?;
        let path = PathBuf::from(value);
        path.is_file().then_some(path)
    }
}

/// A file of flags in a wrapper of the shell. The flake chose the wrapper, so
/// nothing outside `root` is read.
fn wrapper_flags(root: &Path, tool: &str, file: &str) -> Option<String> {
    let path = Path::new(tool).join("nix-support").join(file);
    let path = path.canonicalize().ok()?;
    let meta = fs::metadata(&path).ok()?;
    (path.starts_with(root) && meta.is_file() && meta.len() < MAX_SEARCH_PATH as u64)
        .then(|| fs::read_to_string(&path).ok())?
}

/// Bash single quoting.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Whether Bash reads `<name> ()` as a function definition. Reserved
/// words and other names need the `function` keyword.
fn bare_function_name(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if",
        "in", "select", "then", "time", "until", "while",
    ];
    !RESERVED.contains(&name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:@%,+/-".contains(&b))
}

/// Replace `from` with `to` in Bash code, so that it reads as the literal
/// text `to` wherever it lands: unquoted, in single quotes, in double
/// quotes or in `$'…'`. The input is a body as `declare -f` prints it. A
/// comment is copied unchanged, since a quote inside it opens nothing.
/// `case` … `esac` is followed through its parts, since a pattern's `)` has
/// no `(` in Bash's output: the subject up to `in`, patterns up to their
/// `)`, and each arm's commands up to `;;`, `;&`, `;;&` or `esac`.
/// Arithmetic (`$((…))`, `((…))`) has no reserved words. Here-documents are
/// not tracked.
fn place(code: &str, from: &str, to: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        /// After `case`, until `in`.
        Subject,
        /// A pattern list, until its `)`.
        Pattern,
        /// An arm's commands.
        Arm,
    }
    #[derive(Clone)]
    enum Context {
        /// Unquoted: open parentheses, whether this is arithmetic, and the
        /// open `case`s, innermost last.
        Code {
            depth: u32,
            arith: bool,
            cases: Vec<Case>,
        },
        Single,
        Double,
        Ansi,
    }
    let code_frame = |arith| Context::Code {
        depth: 0,
        arith,
        cases: Vec::new(),
    };
    let escaped = |special: &[char]| {
        let mut text = String::new();
        for c in to.chars() {
            if special.contains(&c) {
                text.push('\\');
            }
            text.push(c);
        }
        text
    };
    // Whether the next word would start a command, where reserved words
    // are recognized.
    let command_position = |out: &str| {
        let text = out.trim_end_matches([' ', '\t']);
        match text.chars().next_back() {
            None => true,
            Some(p) if "\n;&|({".contains(p) => true,
            Some(_) => matches!(
                text.rsplit(|c: char| c.is_whitespace() || ";&|(){}".contains(c))
                    .next(),
                Some("do" | "then" | "else" | "elif" | "if" | "while" | "until" | "time" | "!")
            ),
        }
    };
    // Whether the next word starts a pattern list: right after `in` or an
    // arm's terminator, not after `|`.
    let list_start = |out: &str| {
        let text = out.trim_end();
        text.ends_with(";;")
            || text.ends_with(";&")
            || text
                .strip_suffix("in")
                .is_some_and(|before| before.chars().next_back().is_none_or(char::is_whitespace))
    };
    let word_start = |out: &str| {
        out.chars()
            .next_back()
            .is_none_or(|p| p.is_whitespace() || ";&|()<>".contains(p))
    };
    let keyword = |rest: &str, word: &str| {
        rest.strip_prefix(word).is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || ";&|)".contains(c))
        })
    };
    let mut stack = vec![code_frame(false)];
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(c) = rest.chars().next() {
        let at = stack.len() - 1;
        let next = rest[c.len_utf8()..].chars().next();
        let mut word = None;
        if let Context::Code {
            arith: false,
            cases,
            ..
        } = &mut stack[at]
            && word_start(&out)
        {
            // `#` starting a word comments out the rest of the line.
            if c == '#' {
                let end = rest.find('\n').unwrap_or(rest.len());
                out += &rest[..end];
                rest = &rest[end..];
                continue;
            }
            match cases.last().copied() {
                Some(Case::Subject) => {
                    if keyword(rest, "in") {
                        *cases.last_mut().unwrap() = Case::Pattern;
                        word = Some("in");
                    }
                }
                Some(Case::Pattern) => {
                    if list_start(&out) && keyword(rest, "esac") {
                        cases.pop();
                        word = Some("esac");
                    }
                }
                Some(Case::Arm) | None => {
                    if command_position(&out) {
                        if keyword(rest, "case") {
                            cases.push(Case::Subject);
                            word = Some("case");
                        } else if !cases.is_empty() && keyword(rest, "esac") {
                            cases.pop();
                            word = Some("esac");
                        } else if rest.starts_with("((") {
                            word = Some("((");
                        }
                    }
                }
            }
        }
        if let Some(word) = word {
            if word == "((" {
                stack.push(code_frame(true));
            }
            out += word;
            rest = &rest[word.len()..];
            continue;
        }
        if !from.is_empty() && rest.starts_with(from) {
            out += &match stack[at] {
                Context::Code { .. } => quote(to),
                // Close the quotes around a quoted word.
                Context::Single => format!("'{}'", quote(to)),
                Context::Double => escaped(&['\\', '"', '$', '`']),
                Context::Ansi => escaped(&['\\', '\'']),
            };
            rest = &rest[from.len()..];
            continue;
        }
        let mut take = c.len_utf8();
        match (&mut stack[at], c) {
            (Context::Code { .. } | Context::Double | Context::Ansi, '\\') => {
                take += next.map_or(0, char::len_utf8);
            }
            (Context::Code { .. } | Context::Double, '$') if rest[1..].starts_with("((") => {
                take += 2;
                stack.push(code_frame(true));
            }
            (Context::Code { .. } | Context::Double, '$') if next == Some('(') => {
                take += 1;
                stack.push(code_frame(false));
            }
            (Context::Code { .. }, '$') if next == Some('\'') => {
                take += 1;
                stack.push(Context::Ansi);
            }
            (Context::Code { .. }, '\'') => stack.push(Context::Single),
            (Context::Code { .. }, '"') => stack.push(Context::Double),
            (
                Context::Code {
                    depth: 0,
                    arith: false,
                    cases,
                },
                ';',
            ) if cases.last() == Some(&Case::Arm) => {
                let end = [";;&", ";;", ";&"]
                    .into_iter()
                    .find(|t| rest.starts_with(t));
                if let Some(end) = end {
                    *cases.last_mut().unwrap() = Case::Pattern;
                    take = end.len();
                }
            }
            (Context::Code { depth, cases, .. }, '(') => {
                // A pattern list may open with `(`, which its `)` closes.
                if !(cases.last() == Some(&Case::Pattern) && list_start(&out)) {
                    *depth += 1;
                }
            }
            (
                Context::Code {
                    depth,
                    arith,
                    cases,
                },
                ')',
            ) => {
                if *depth > 0 {
                    *depth -= 1;
                } else if *arith {
                    // `))` closes arithmetic.
                    if next == Some(')') {
                        take += 1;
                    }
                    if at > 0 {
                        stack.pop();
                    }
                } else if cases.last() == Some(&Case::Pattern) {
                    *cases.last_mut().unwrap() = Case::Arm;
                } else if at > 0 {
                    stack.pop();
                }
            }
            (Context::Single | Context::Ansi, '\'') | (Context::Double, '"') => {
                stack.pop();
            }
            _ => {}
        }
        out += &rest[..take];
        rest = &rest[take..];
    }
    out
}

/// Upstream keeps a function's body between its braces.
fn function_body(declared: &str) -> String {
    let body = declared.strip_prefix('{').unwrap_or(declared);
    let body = body.strip_suffix('\n').unwrap_or(body);
    let body = body.strip_suffix('}').unwrap_or(body);
    body.to_owned()
}

/// Evaluate and capture the development environment of an installable. Fails
/// if one of the flake's locked inputs cannot be had.
pub fn capture(session: &Session, text: Option<&str>) -> Result<Captured> {
    let (flake, attr) = shell(session, text)?;
    Ok(capture_flake(session, &flake, &attr, Missing::Refuse)?.0)
}

/// Like [capture], but go on without inputs that cannot be had unless
/// evaluation needs one.
pub fn capture_available(session: &Session, text: Option<&str>) -> Result<Captured> {
    Ok(capture_source(session, text)?.0)
}

/// [capture_available], also returning the flake that the shell comes from, for
/// a caller that looks at its files before it runs any of the shell.
pub fn capture_source(session: &Session, text: Option<&str>) -> Result<(Captured, Flake)> {
    let (flake, attr) = shell(session, text)?;
    capture_flake(session, &flake, &attr, Missing::Record)
}

/// [capture] of `attr` (empty for the default shell) in the flake in `dir`.
/// `dir` is a path, never parsed as a reference, so a `#` or `?` in it stays
/// part of the path.
pub fn capture_dir(session: &Session, dir: &Path, attr: &str) -> Result<Captured> {
    let flake = flake_in(dir)?;
    Ok(capture_flake(session, &flake, attr, Missing::Refuse)?.0)
}

/// [capture_available] for a directory, as [capture_dir].
pub fn capture_dir_available(session: &Session, dir: &Path, attr: &str) -> Result<Captured> {
    let flake = flake_in(dir)?;
    Ok(capture_flake(session, &flake, attr, Missing::Record)?.0)
}

/// [capture_available] for a parsed reference.
pub fn capture_flake_available(
    session: &Session,
    flake: &FlakeRef,
    attr: &str,
) -> Result<Captured> {
    Ok(capture_flake(session, flake, attr, Missing::Record)?.0)
}

// The flake and attribute that `text` selects.
fn shell(session: &Session, text: Option<&str>) -> Result<(FlakeRef, String)> {
    match session.installable(text.unwrap_or("."))? {
        Installable::Flake { flake, attr, .. } => Ok((flake, attr)),
        _ => Err(Error::Unsupported(
            "store paths as development shells".into(),
        )),
    }
}

fn flake_in(dir: &Path) -> Result<FlakeRef> {
    Ok(FlakeRef::Local {
        path: dir.to_owned(),
        git: None,
        params: BTreeMap::new(),
    })
}

fn capture_flake(
    session: &Session,
    flake: &FlakeRef,
    attr: &str,
    missing: Missing,
) -> Result<(Captured, Flake)> {
    let fetches = session.fetches();
    let selected = Select::DevShell((!attr.is_empty()).then_some(attr));
    let evaluation = session.evaluate_with(flake, selected, &fetches, missing)?;
    // A reused evaluation has not looked for its inputs.
    let strict = matches!(missing, Missing::Refuse);
    let flake = &evaluation.flake;
    let closure = &evaluation.resolved.closure;
    let origin = (!flake.is_remote()).then(|| Origin {
        root: flake.root.clone(),
        flake: if flake.flake_dir.is_empty() {
            ".".into()
        } else {
            flake.flake_dir.clone()
        },
        // As the evaluator found it, so every spelling of one shell shares
        // its hook grant.
        attribute: closure.attribute.clone(),
    });
    let with_origin = |mut captured: Captured| {
        if let Some(var) = captured
            .env
            .get_mut("variables")
            .and_then(|v| v.get_mut("NIX_BUILD_CORES"))
            .and_then(Value::as_object_mut)
        {
            var.insert(
                "value".into(),
                Value::String(build_cores(session.settings.cores)),
            );
        }
        let root = session.root.canonicalize();
        captured.place_store(root.as_ref().unwrap_or(&session.root));
        captured.origin = origin.clone();
        captured
    };

    let identity = format!("devenv-v2:{}", closure.drv_path);
    let runtime = match session.free_runtime(&identity)? {
        Some(runtime) => runtime,
        None => {
            // Another command builds. A finished shell needs nothing of that. After a
            // saved evaluation, a missing input is only downloaded with the lock. A new
            // evaluation has already downloaded what it needs, without the lock.
            let ready = !strict || matches!(evaluation.inputs.present(session, flake), Ok(Some(_)));
            if ready && let Some(captured) = finished(&session.root, &identity, &closure.drv_path) {
                let work = session.root.join("local").join(shell_build(closure));
                let usage = shell_usage(flake, closure);
                usage.note_unlocked(&session.root, &work, &*session.report);
                session.maybe_auto_gc();
                return Ok((with_origin(captured), evaluation.flake));
            }
            session.runtime(&identity)?
        }
    };
    if strict {
        evaluation.inputs(session)?;
    }
    let saved = runtime
        .usable::<Kept<Captured>>(&*session.report)?
        .filter(|saved| {
            saved.transform_version != jdix_relocate::TRANSFORM_VERSION
                || kept(&session.root, &saved.captured.prefix, &closure.drv_path)
        });
    let current = saved.as_ref().is_some_and(|saved| {
        saved.transform_version == jdix_relocate::TRANSFORM_VERSION
            && !has_old_start(&session.root, &saved.captured)
    });
    let intact = |saved: &Kept<Captured>| kept_unchanged(session, saved, &closure.drv_path);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |now| now.as_secs());
    let failed = |saved: &Kept<Captured>| {
        (saved.unavailable).is_some_and(|at| (at..at.saturating_add(RETRY_SECS)).contains(&now))
    };
    // Whether it opens as an earlier jdix made it. Then its directory can be a new one
    // whose setup failed.
    let mut earlier = false;
    let captured = match saved {
        Some(saved) if current => saved.captured,
        Some(saved) if failed(&saved) && intact(&saved).is_ok() => {
            session.report.warn(&format!(
                "an earlier jdix made this development shell, and {OUTDATED}; it could not be relocated again within the last hour"
            ));
            earlier = true;
            saved.captured
        }
        saved => {
            // The attempt can repair what it shares, or get its id for a new prefix if it is
            // gone. If it is still there, this process holds it from here on.
            let before = saved.as_ref().map_or(Ok(()), intact);
            let (captured, refused) = jdix_core::checks::watch(|| {
                dev_shell_plan(session, &evaluation, &runtime, &fetches)
                    .and_then(|plan| capture_plan(session, &plan, &closure.drv_path, &runtime))
            });
            // It counts, whatever the attempt stopped at.
            let captured = captured.map_err(|err| {
                let err = match session.settings.offline {
                    true => err.reworded(missing_here),
                    false => err,
                };
                match &refused {
                    Some(first) => err.after(&jdix_nix_build::printable_text(first)),
                    None => err,
                }
            });
            match (captured, saved) {
                (Ok(captured), _) => captured,
                // The shell of an earlier version still works, for example
                // offline without what a new one needs. But a failed check, such as a
                // wrong hash or signature, always stops.
                (Err(err), Some(mut saved)) if err.harmless => {
                    // Again, as the attempt can have replaced what it shares.
                    before.and_then(|()| intact(&saved)).map_err(|reason| {
                        Error::msg(format!(
                            "{err}\nThe one that an earlier jdix made can't be used instead: {reason}"
                        ))
                    })?;
                    // Without the note, the next start tries again. It should
                    // after one that was not allowed to build or download.
                    if !session.no_build && !session.settings.offline {
                        saved.unavailable = Some(now);
                        let _ = runtime.publish(&saved);
                    }
                    session.report.warn(&format!(
                        "could not relocate this development shell again, so it stays as an earlier jdix made it, and {OUTDATED}: {err}"
                    ));
                    earlier = true;
                    saved.captured
                }
                (Err(err), _) => return Err(err.into()),
            }
        }
    };
    // Its inputs were built here, unless a cache had them all.
    let work = session.root.join("local").join(shell_build(closure));
    if !earlier && let Some(opened) = crate::old_builds::build(&work) {
        shell_usage(flake, closure).note_opened(&opened, &work, &*session.report);
    }
    drop(runtime);
    session.maybe_auto_gc();
    let captured = with_origin(captured);
    Ok((captured, evaluation.flake))
}

/// What can be wrong with a shell that an earlier version made, for a warning.
const OUTDATED: &str = "what that version got wrong stays broken: some programs can show wrong text, fail or not start, and R can fail to load packages";

/// `err` of an attempt without network. "Not in the binary cache" alone sounds as if the
/// cache had been asked.
fn missing_here(err: Error) -> Error {
    let text = err.to_string();
    match text.contains("not in the binary cache") {
        true => Error::msg(format!(
            "{text}\nOffline, jdix only looks on this machine, and files that it needs are missing here"
        )),
        false => err,
    }
}

/// The recorded capture of `drv_path`, if it is current and all there. The caller has
/// no lock on the records, so this holds the prefix first, and only then reads which
/// one it is: from there on, no collection removes it or what it shares.
fn finished(root: &Path, identity: &str, drv_path: &str) -> Option<Captured> {
    let read = || Runtime::read_in::<Kept<Captured>>(root, identity).ok()?;
    let prefix = Prefix::try_existing(root, &read()?.captured.prefix)?;
    let saved = read()?;
    let current = saved.captured.prefix == prefix.id()
        && saved.transform_version == jdix_relocate::TRANSFORM_VERSION
        && holds(root, &prefix, drv_path)
        && !has_old_start(root, &saved.captured);
    current.then_some(saved.captured)
}

/// Whether the capture has a start script of `buildFHSEnv` as jdix 1.8.1 and earlier wrote
/// them, in the hook or among its inputs. It expects the store in `/nix`.
fn has_old_start(root: &Path, captured: &Captured) -> bool {
    // The hook is only adapted on Linux. Nothing else has such a script.
    let hook = captured.env["variables"]["shellHook"]["value"].as_str();
    let hook = hook.filter(|_| cfg!(target_os = "linux"));
    crate::share::has_old_start(root, &root.join(&captured.prefix), hook)
}

/// Whether kept prefix `id` still holds the capture of `drv_path` that this version
/// made, and what it shares is in its place. After `store gc` removes a prefix, a later
/// one can reuse its id, also one of another version.
fn kept(root: &Path, id: &str, drv_path: &str) -> bool {
    Prefix::existing(root, id).is_some_and(|prefix| holds(root, &prefix, drv_path))
}

/// [kept] for a capture of another version. This one can't check what that one
/// made, but only that nothing changed since, and that no original it was made from is
/// damaged, as far as it is still there. Nobody may have looked at them, for example if
/// something else could not be had.
fn kept_unchanged(session: &Session, saved: &Kept<Captured>, drv_path: &str) -> Result<()> {
    let root = &session.root;
    // Without a record of its own, a prefix that this version made can have the id of the
    // one that is gone. Before jdix 1.5, neither the marker nor the record had a version.
    let same =
        |prefix: &Prefix| crate::store::made_by(&prefix.dir) == Some(saved.transform_version);
    let prefix = Prefix::existing(root, &saved.captured.prefix)
        .filter(|prefix| is_of(prefix, drv_path) && same(prefix));
    let prefix = prefix.ok_or_else(|| Error::msg("it is no longer there"))?;
    crate::share::unchanged(root, &prefix.dir).map_err(|path| {
        Error::msg(format!(
            "{}, which it shares, was changed or removed, or what shows that it wasn't is gone",
            path.display()
        ))
    })?;
    let originals = crate::share::originals(&prefix.dir)?;
    Narinfos::new(root).check(&session.client.borrow(), &originals)
}

fn holds(root: &Path, prefix: &Prefix, drv_path: &str) -> bool {
    is_of(prefix, drv_path)
        && crate::store::is_current(&prefix.dir)
        && crate::share::in_place(root, &prefix.dir)
}

fn is_of(prefix: &Prefix, drv_path: &str) -> bool {
    fs::read(prefix.dir.join(MARKER))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Marker>(&bytes).ok())
        .is_some_and(|marker| marker.logical == drv_path && marker.path == prefix.path())
}

/// Refuse a capture larger than [Runtime::read] accepts, before it is kept.
fn keepable(captured: &Captured) -> Result<()> {
    let size = serde_json::to_vec(captured)?.len();
    if size as u64 > crate::realise::MAX_RECEIPT {
        return Err(Error::msg(format!(
            "the development environment is too large to keep ({size} bytes)"
        )));
    }
    Ok(())
}

fn dev_shell_plan(
    session: &Session,
    evaluation: &Evaluation,
    runtime: &Runtime,
    fetches: &jdix_nix_build::LockedFetches<'_, crate::realise::Send>,
) -> std::result::Result<DevShellPlan, Failure> {
    let snapshot = &evaluation.flake.snapshot;
    let closure = &evaluation.resolved.closure;
    #[derive(Serialize, Deserialize)]
    struct Saved {
        receipt: DevShellReceipt,
    }
    let identity = format!("devshell:{}", closure.drv_path);
    if let Some(saved) = runtime.usable_for::<Saved>(&identity, &*session.report)? {
        let plan = saved
            .receipt
            .replay(snapshot, closure, &session.client.borrow(), &runtime.store)
            .map_err(|err| {
                Failure::from(err)
                    .reworded(|err| crate::realise::receipt_replay_error(&closure.drv_path, err))
            })?;
        session.keep_replayed(saved.receipt.narinfos());
        return Ok(plan);
    }
    let substituter = session.substituter();
    let result = session.try_repairing(&runtime.store, || {
        snapshot.dev_shell_recorded_concurrent(
            closure,
            &session.client.borrow(),
            &runtime.store,
            |key| substituter.get(key),
        )
    });
    if result.is_ok() {
        substituter.keep_narinfos(&*session.report);
    }
    substituter.flush_debug(&*session.report);
    match result {
        Ok((plan, receipt)) => {
            runtime.try_publish_for(&identity, &Saved { receipt })?;
            Ok(plan)
        }
        Err(substitution) => {
            session.report.debug(&format!(
                "building the development shell's inputs: {substitution}"
            ));
            let plan = local_plan(session, evaluation, runtime, fetches);
            match substitution.harmless {
                true => plan,
                // Whatever stopped the builds, this comes first.
                false => plan.map_err(|failure| Failure {
                    error: match substitution.to_string() {
                        text if text == failure.to_string() => failure.error,
                        text => Error::msg(format!("{text}; building instead: {failure}")),
                    },
                    harmless: false,
                }),
            }
        }
    }
}

/// The name of the directory in `<root>/local` where the inputs of a
/// development shell are built.
fn shell_build(closure: &FlakeClosure) -> String {
    let key = hex::encode(Sha256::digest(closure.drv_path.as_bytes()));
    format!("{}{key}", crate::old_builds::SHELL)
}

fn shell_usage(flake: &Flake, closure: &FlakeClosure) -> Usage {
    Usage::new(flake, &closure.attribute, None)
}

/// Clear `work`, where earlier setups of the same shell or builds of the same package
/// were, for a new one. Their downloads stay in [EARLIER] until one has built everything,
/// also if one fails or is killed: [crate::projects::earlier] finds them there. False if
/// nothing stays, as it was for another project, is not there or can't be sorted out.
///
/// The caller holds the runtime lock, without which no other command uses or deletes
/// `work`.
pub(crate) fn keep_downloads(
    work: &Path,
    flake: &Flake,
    closure: &FlakeClosure,
    report: &dyn crate::Reporter,
) -> io::Result<bool> {
    crate::share::space()?;
    if crate::projects::is_for(work, flake) {
        match sort_out_downloads(work, closure) {
            Ok(()) => return Ok(true),
            // They only save a download, so this doesn't stop the setup.
            Err(err) => report.debug(&format!("clearing {}: {err}", work.display())),
        }
    }
    crate::realise::remove_tree(work)?;
    Ok(false)
}

/// Each step leaves what the next call understands.
fn sort_out_downloads(work: &Path, closure: &FlakeClosure) -> io::Result<()> {
    use crate::realise::remove_tree;
    // All at once, as what is in there is moved and deleted. None if it is no directory.
    let entries = |dir: &Path| match fs::read_dir(dir) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>(),
        Err(err) => match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(Vec::new()),
            _ => Err(err),
        },
    };
    // Only these can be taken again. The others would only need space.
    let downloads: BTreeSet<&OsStr> = (closure.derivations.values())
        .flat_map(|drv| drv.outputs.iter().map(move |output| (drv, output)))
        .filter(|(drv, (name, _))| drv.json["outputs"][name].get("hash").is_some())
        .filter_map(|(_, (_, path))| Path::new(path).file_name())
        .collect();
    let has_download = |build: &Path| -> io::Result<bool> {
        let outputs = entries(build)?;
        Ok((outputs.iter()).any(|output| downloads.contains(&*output.file_name())))
    };
    let (builds, earlier) = (work.join("builds"), work.join(EARLIER));
    let is_there = crate::fs::is_there;
    // A package's receipt is the same sign. First, so that no later command tries to
    // restore what is only half there.
    let (receipt, finished) = (work.join(RECEIPT), work.join(FINISHED));
    if is_there(&receipt)? {
        fs::rename(&receipt, &finished)?;
    }
    if is_there(&builds)? && is_there(&finished)? {
        // It has all that it took from an earlier one.
        remove_tree(&earlier)?;
    }
    if is_there(&builds)? && !is_there(&earlier)? {
        fs::rename(&builds, &earlier)?;
    }
    if is_there(&finished)? && is_there(&earlier)? {
        fs::rename(&finished, earlier.join(FINISHED))?;
    }
    for build in entries(&earlier)? {
        if build.file_name() != FINISHED && !has_download(&build.path())? {
            remove_tree(&build.path())?;
        }
    }
    // Of one that stopped. Each download can be damaged or only half there, so the first
    // and the last one stay.
    for build in entries(&builds)? {
        if !has_download(&build.path())? {
            continue;
        }
        // It doesn't speak for this one. First, as each step can be the last.
        remove_tree(&earlier.join(FINISHED))?;
        let mut to = earlier.join(build.file_name());
        if is_there(&to)? {
            to.as_mut_os_string().push("-last");
            remove_tree(&to)?;
        }
        fs::rename(build.path(), to)?;
    }
    let state = jdix_store::state_directory(&work.join("store"))?;
    for entry in entries(work)?.iter().map(fs::DirEntry::path) {
        if entry == state {
            // Not the directory itself, which shows that jdix made this.
            for entry in entries(&state)? {
                remove_tree(&entry.path())?;
            }
        } else if entry != earlier && !crate::projects::is_note(&entry) {
            remove_tree(&entry)?;
        }
    }
    // Without it, 64 newer builds of the project hide this one.
    let _ = crate::projects::renew(work);
    Ok(())
}

fn local_plan(
    session: &Session,
    evaluation: &Evaluation,
    runtime: &Runtime,
    fetches: &jdix_nix_build::LockedFetches<'_, crate::realise::Send>,
) -> std::result::Result<DevShellPlan, Failure> {
    let snapshot = &evaluation.flake.snapshot;
    let closure = &evaluation.resolved.closure;
    if session.no_build {
        return Err(Failure::harmless(Error::msg(format!(
            "refusing to build '{}' locally (--no-build, --dry-run or max-jobs = 0) and no binary cache substituted it",
            closure.drv_path
        ))));
    }
    match check_sandbox() {
        Ok(jdix_nix_build::SandboxCheck::Verified) => {}
        Ok(_) => return Err(Failure::harmless(crate::realise::unverified_sandbox())),
        Err(err) => {
            return Err(Failure::harmless(Error::msg(format!(
                "the build sandbox is unavailable: {err}"
            ))));
        }
    }
    // Nothing here needs the old record, but one of a newer jdix has to stay, with its build.
    let identity = format!("shell-objects:{}", closure.drv_path);
    runtime.usable_for::<Local>(&identity, &*session.report)?;
    let build = shell_build(closure);
    let work = session.root.join("local").join(&build);
    let kept = keep_downloads(&work, &evaluation.flake, closure, &*session.report)?;
    let (store, builds) = (work.join("store"), work.join("builds"));
    // As for a package.
    crate::fs::make_private(&jdix_store::state_directory(&store)?)?;
    crate::fs::make_private(&store)?;
    crate::fs::make_private(&builds)?;
    if !kept {
        crate::projects::record(&work, &evaluation.flake)?;
    }
    shell_usage(&evaluation.flake, closure).note(&work, &*session.report);
    let earlier = crate::projects::earlier(
        &session.root,
        &evaluation.flake,
        &session.finished.borrow().dirs(&evaluation.flake),
    )?;
    let inputs = evaluation.inputs.get(session, &evaluation.flake)?;
    let go_proxy = jdix_nix_build::PublicGoProxy::undecided();
    let mut options = jdix_nix_build::PlanOptions::new()
        .with_public_go_proxy(&go_proxy)
        .with_fixed_builders()
        .with_inputs(inputs)
        .with_fetches(fetches)
        .with_signed_store(&runtime.store)
        .with_earlier_builds(&earlier);
    if let Some(cores) = session.settings.cores {
        options = options.with_cores(cores);
    }
    if let Some(max_jobs) = session.max_jobs {
        options = options.with_max_jobs(max_jobs);
    }
    let substituter = session.substituter();
    let recorded = session.try_repairing(&runtime.store, || {
        snapshot.plan_dev_shell_recorded_concurrent(
            closure,
            &session.client.borrow(),
            jdix_nix_build::BuildDirs::new(&store, &builds),
            options,
            |key: &str| substituter.get(key),
        )
    });
    if let Ok(recorded) = &recorded {
        substituter.keep_narinfos_of(recorded.plan(), &*session.report);
    }
    substituter.flush_debug(&*session.report);
    let mut recorded = recorded?;
    recorded.take_finished(&session.finished.borrow().of(&evaluation.flake))?;
    session.warn_skipped(&evaluation.flake, inputs);
    crate::realise::warn_damaged(&*session.report, recorded.plan());
    session.warn_refused_by(recorded.plan(), None);
    session.allow_builds(&evaluation.flake, recorded.plan())?;
    let got = session.announce_reused(recorded.plan());
    let shared = Shared::new(build, recorded.plan());
    let mut send = session.sender();
    let (plan, _receipt) = session.asking_for_go_modules(&evaluation.flake, |ask| {
        recorded.realize_dev_shell_trusted_choosing(closure, |request| send(request), ask)
    })?;
    session.remember_got(got);
    // Only a warning about a damaged download and the next [keep_downloads] depend on it,
    // and whether this shell replaces an earlier one: without it, both stay.
    if std::fs::write(work.join(FINISHED), "").is_ok() {
        // The new build has what it took from there.
        let _ = crate::realise::remove_tree(&work.join(EARLIER));
    }
    // The next change of the project most likely needs the same objects.
    runtime.try_publish_for(&identity, &Local::shell(shared))?;
    Ok(plan)
}

fn build_cores(cores: Option<u32>) -> String {
    match cores {
        Some(0) | None => std::thread::available_parallelism()
            .map_or(1, usize::from)
            .to_string(),
        Some(n) => n.to_string(),
    }
}

fn capture_plan(
    session: &Session,
    plan: &DevShellPlan,
    drv_path: &str,
    runtime: &Runtime,
) -> std::result::Result<Captured, Failure> {
    let task = Task::start("relocating the development shell");
    let (env, mut prefix, shared) = capture_environment(session, plan, runtime)?;
    task.finish();
    let captured = record(&env, session.settings.cores, prefix.id())?;
    keepable(&captured).map_err(Failure::harmless)?;
    crate::share::space()?;
    prefix.retain_with(drv_path, &prefix.path(), shared)?;
    // In a terminal from the internet, macOS labels every file that jdix writes, and
    // nothing can tell such a file from one that was changed later. The shell opens,
    // but the next one gets new files.
    if shared || cfg!(target_os = "linux") || session.reusable_prefix(&prefix).is_some() {
        runtime.try_publish(&Kept {
            captured: &captured,
            transform_version: jdix_relocate::TRANSFORM_VERSION,
            unavailable: None,
        })?;
    }
    Ok(captured)
}

/// Run the shell's setup in this platform's sandbox. The variables and
/// functions it left name the inputs in the returned prefix, or in the shared
/// directory if that prefix uses it.
#[cfg(target_os = "linux")]
fn capture_environment(
    session: &Session,
    plan: &DevShellPlan,
    runtime: &Runtime,
) -> std::result::Result<(DevEnvironment, Prefix, bool), Failure> {
    let mut env = plan.environment_trusted()?;
    let prefix = Prefix::create(&session.root)?;
    let shell = ("development shell", plan as &dyn crate::share::Sharing);
    let (root, report) = (&session.root, &*session.report);
    let shared = crate::share::try_relocate(runtime, root, report, shell, &prefix.dir, false)?;
    match &shared {
        Some((shared, own)) => env.relocate_beside(own, shared)?,
        None => env.relocate(&plan.relocate_inputs(&prefix.path(), &prefix.path())?)?,
    }
    Ok((env, prefix, shared.is_some()))
}

/// Seatbelt can't show the inputs at another path, so setup already runs over
/// the ones that the shell uses, and the values need no change.
#[cfg(target_os = "macos")]
fn capture_environment(
    session: &Session,
    plan: &DevShellPlan,
    runtime: &Runtime,
) -> std::result::Result<(DevEnvironment, Prefix, bool), Failure> {
    let prefix = Prefix::create(&session.root)?;
    let shell = ("development shell", plan as &dyn crate::share::Sharing);
    let (root, report) = (&session.root, &*session.report);
    let shared = crate::share::try_relocate(runtime, root, report, shell, &prefix.dir, false)?;
    // In the prefix, so that `store gc` takes both if this process is killed.
    let scratch = prefix.dir.join("b");
    crate::fs::make_private(&scratch)?;
    let env = match &shared {
        Some((shared, own)) => {
            let mut env = plan.environment_beside_trusted(shared, own, root, &scratch)?;
            // Programs must not take the root for the store directory. jdix 1.7
            // knows only a prefix as such a value, so the capture says so itself.
            if let Some(var) = env.variables.get_mut("NIX_STORE")
                && let ShellVariable::Exported(value) = var
                && Path::new(value) == root
            {
                *var = ShellVariable::Var(std::mem::take(value));
            }
            env
        }
        None => {
            let path = prefix.path();
            let own = plan.relocate_inputs(&path, &path)?;
            plan.environment_relocated_trusted(&own, &path, &scratch)?
        }
    };
    crate::realise::remove_tree(&scratch)?;
    Ok((env, prefix, shared.is_some()))
}

/// The directory setup ran in, which holds the shell's outputs: always
/// [BUILD_DIR] on Linux, and a new scratch directory each time on macOS.
fn build_dir(env: &DevEnvironment) -> Result<&str> {
    let mut dirs = env
        .outputs
        .values()
        .map(|output| output.path.rsplit_once('/').map_or("", |(dir, _)| dir));
    match dirs.next() {
        Some(dir) if dir.len() > 1 && dir.starts_with('/') && dirs.all(|other| other == dir) => {
            Ok(dir)
        }
        _ => Err(Error::msg(
            "the development environment has no single build directory",
        )),
    }
}

/// Replace the directory `from`, and it in paths below it, with `to`. A
/// longer name (`<from>2`) or a path that only ends or goes on with it
/// (`/other<from>`) is another path and stays. Options such as `-I<from>`
/// and `file://<from>` do name it.
fn replace_dir(text: &str, from: &str, to: &str) -> String {
    let in_name = |c: char| c.is_alphanumeric() || !c.is_ascii() || "._-+@%~".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut end = 0;
    // Whether the path characters directly before a match have a slash and
    // a name.
    let (mut slash, mut name) = (false, false);
    for (at, _) in text.match_indices(from) {
        let between = &text[end..at];
        for c in between.chars() {
            match c {
                '/' => slash = true,
                c if in_name(c) => name = true,
                _ => (slash, name) = (false, false),
            }
        }
        out += between;
        end = at + from.len();
        let longer = (slash && name) || text[end..].chars().next().is_some_and(in_name);
        out += if longer { from } else { to };
        (slash, name) = (true, true);
    }
    out + &text[end..]
}

/// The record of a captured environment whose inputs are in kept prefix
/// `prefix`. Setup's directory is gone by then, so the record has
/// [BUILD_DIR] for it, and captures of one shell do not differ in it. A
/// value that has `/build` from the project itself stays as it is.
fn record(env: &DevEnvironment, cores: Option<u32>, prefix: String) -> Result<Captured> {
    let placeholders: Vec<(String, String)> = env
        .outputs
        .values()
        .map(|o| (o.path.clone(), o.store_path.clone()))
        .collect();
    let build = build_dir(env)?;
    let recorded_dir = |text: &str| {
        if build == BUILD_DIR {
            text.to_owned()
        } else {
            replace_dir(text, build, BUILD_DIR)
        }
    };
    let logical = |text: &str| {
        let mut text = text.to_owned();
        for (placeholder, store_path) in &placeholders {
            text = text.replace(placeholder.as_str(), store_path);
        }
        recorded_dir(&text)
    };
    let mut variables = Map::new();
    for (name, var) in &env.variables {
        // The sandbox's shell state, which upstream does not record.
        if SANDBOX_ONLY.contains(&name.as_str()) {
            continue;
        }
        let value = match var {
            ShellVariable::Exported(v) | ShellVariable::Var(v) => {
                // passAsFile values name files in the sandbox's build directory.
                if name.ends_with("Path")
                    && v.strip_prefix(build)
                        .is_some_and(|rest| rest.starts_with('/'))
                {
                    continue;
                }
                let v = match name.as_str() {
                    "name" => format!("{v}-env"),
                    "OLDPWD" => String::new(),
                    // As a builder sees it: `0` (or unset) means every CPU.
                    "NIX_BUILD_CORES" => build_cores(cores),
                    _ => logical(v),
                };
                let kind = if matches!(var, ShellVariable::Exported(_)) {
                    "exported"
                } else {
                    "var"
                };
                json!({ "type": kind, "value": v })
            }
            ShellVariable::Array(items) => json!({
                "type": "array",
                "value": items.iter().map(|i| logical(i)).collect::<Vec<_>>(),
            }),
            ShellVariable::Associative(items) => {
                let mut taken: BTreeMap<String, usize> = BTreeMap::new();
                for key in items.keys() {
                    *taken.entry(recorded_dir(key)).or_default() += 1;
                }
                let key = |key: &String| {
                    let recorded = recorded_dir(key);
                    // Never drop an element because another one gets, has or
                    // keeps the same key.
                    if taken[&recorded] > 1 || items.contains_key(&recorded) {
                        key.clone()
                    } else {
                        recorded
                    }
                };
                json!({
                    "type": "associative",
                    "value": items.iter().map(|(k, v)| (key(k), logical(v))).collect::<BTreeMap<_, _>>(),
                })
            }
        };
        variables.insert(name.clone(), value);
    }
    variables.insert(
        "IN_NIX_SHELL".into(),
        json!({ "type": "exported", "value": "impure" }),
    );
    // Upstream's environment always exports this, so `configurePhase` in a
    // dev shell keeps dependency tracking (recorded from Nix 2.36.1).
    variables.insert(
        "dontAddDisableDepTrack".into(),
        json!({ "type": "exported", "value": "1" }),
    );
    let functions: Map<String, Value> = env
        .functions
        .iter()
        .map(|(name, body)| (name.clone(), Value::String(function_body(&logical(body)))))
        .collect();
    let mut environment = json!({ "bashFunctions": functions, "variables": variables });
    // The kept record has this order.
    environment.sort_all_objects();
    Ok(Captured {
        env: environment,
        outputs: env
            .outputs
            .iter()
            .map(|(name, o)| (name.clone(), o.store_path.clone()))
            .collect(),
        prefix,
        origin: None,
    })
}

/// Point `profile` at a new generation holding this environment, unless the
/// current generation already holds the same one. Either way, the profile
/// ends up with its lock file and recorded as a root.
pub fn write_profile(root: &Path, profile: &Path, captured: &Captured) -> Result<()> {
    // Held by this process from here on, so `store gc` cannot remove it
    // before its root is recorded.
    Prefix::existing(root, &captured.prefix)
        .ok_or_else(|| Error::msg("the development environment is no longer kept"))?;
    let json = captured.json();
    let digest = hex::encode(&Sha256::digest(json.as_bytes())[..16]);
    let target = captured.dir(root).join(format!("env-{digest}.json"));
    if !fs::read(&target).is_ok_and(|kept| kept == json.as_bytes()) {
        let mut temp = tempfile::NamedTempFile::new_in(captured.dir(root))?;
        std::io::Write::write_all(&mut temp, json.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&target).map_err(|e| e.error)?;
    }
    let profile = std::path::absolute(profile)?;
    let parent = profile
        .parent()
        .ok_or_else(|| Error::msg("invalid profile path"))?;
    let name = profile
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::msg("invalid profile path"))?;
    // As upstream: the profile's directory must already exist.
    if !parent.is_dir() {
        return Err(Error::msg(format!(
            "cannot read directory \"{}\": No such file or directory",
            parent.display()
        )));
    }
    let _lock = lock_profile(&profile)?;
    let current = match fs::symlink_metadata(&profile) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(Error::msg(format!(
                "'{}' is not a profile: a file is in the way",
                profile.display()
            )));
        }
        Ok(_) => Some(fs::read_link(&profile)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let generations = generations(parent, name)?;
    let unchanged = generations
        .iter()
        .find(|(_, link)| current.as_deref() == Some(Path::new(link)))
        .is_some_and(|(_, link)| fs::read_link(parent.join(link)).is_ok_and(|t| t == target));
    if !unchanged {
        let next = generations.iter().map(|(n, _)| *n).max().unwrap_or(0) + 1;
        let link = format!("{name}-{next}-link");
        symlink(&target, parent.join(&link))?;
        let temp = parent.join(format!(".{name}.jdix-tmp-{}", std::process::id()));
        let _ = fs::remove_file(&temp);
        symlink(&link, &temp)?;
        fs::rename(&temp, &profile)?;
    }
    store::register(root, &profile)
}

/// An exclusive lock on `<profile>.lock`, held from reading a profile's
/// current generation until its generation links are changed, as
/// `print-dev-env --profile` and `profile wipe-history` do. The file is
/// removed while the lock is still held, so none is left beside the
/// profile, as upstream leaves none.
pub struct ProfileLock {
    path: PathBuf,
    _file: fs::File,
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Take the [ProfileLock] of `profile`. Fails with `NotFound` when the
/// profile's directory does not exist.
pub fn lock_profile(profile: &Path) -> std::io::Result<ProfileLock> {
    use std::os::unix::fs::MetadataExt;
    let mut path = profile.as_os_str().to_owned();
    path.push(".lock");
    let path = PathBuf::from(path);
    loop {
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.lock()?;
        // A holder that finished removed the file it locked; this lock
        // counts only if it is still on the file the path names.
        let held = file.metadata()?;
        match fs::metadata(&path) {
            Ok(now) if now.dev() == held.dev() && now.ino() == held.ino() => {
                return Ok(ProfileLock { path, _file: file });
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
}

/// `<name>-<n>-link` entries beside a profile.
pub fn generations(parent: &Path, name: &str) -> Result<Vec<(u64, String)>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let file = entry?.file_name();
        let Some(file) = file.to_str() else { continue };
        if let Some(n) = file
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|rest| rest.strip_suffix("-link"))
            .and_then(|n| n.parse::<u64>().ok())
        {
            found.push((n, file.to_owned()));
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// jdix-nix-build captures shells for mise with a list of its own.
    #[test]
    fn both_captures_leave_out_the_same_sandbox_variables() {
        let theirs = jdix_nix_build::DEV_SHELL_SANDBOX_ONLY;
        for name in NOT_IN_SCRIPT.iter().chain(SANDBOX_ONLY) {
            // Bash's own, which it does not export, and two that are left
            // out there only with the sandbox's value.
            let by_value = ["NIX_ENFORCE_PURITY", "NIX_SSL_CERT_FILE", "SSL_CERT_FILE"];
            if ["HOSTNAME", "OPTIND"].contains(name) || by_value.contains(name) {
                continue;
            }
            assert!(theirs.contains(name), "jdix-nix-build keeps {name}");
        }
        for name in theirs {
            // The script has a value of its own for these.
            let set = [
                "OLDPWD",
                "IN_NIX_SHELL",
                "SHELL",
                "shellHook",
                "out",
                "outputs",
            ];
            // Upstream's scripts have the builder too. The sandbox sets
            // neither of the names, and Bash keeps `_` to itself.
            let harmless = ["builder", "USER", "LOGNAME", "_"];
            assert!(
                NOT_IN_SCRIPT.contains(&name)
                    || SANDBOX_ONLY.contains(&name)
                    || set.contains(&name)
                    || harmless.contains(&name),
                "jdix-flake keeps {name}"
            );
        }
    }

    fn captured() -> Captured {
        Captured {
            env: json!({
                "bashFunctions": { "greet": " \n    echo hi\n" },
                "variables": {
                    "FOO": { "type": "exported", "value": "it's" },
                    "BASH": { "type": "var", "value": "/x/bash" },
                    "HOME": { "type": "exported", "value": "/homeless-shelter" },
                    "list": { "type": "array", "value": ["a", "b c"] },
                    "none": { "type": "array", "value": [] },
                    "out": { "type": "exported", "value": "/nix/store/aaaa-shell" },
                    "flags": { "type": "exported", "value": "-L/nix/store/aaaa-shell/lib" },
                },
            }),
            outputs: BTreeMap::from([("out".into(), "/nix/store/aaaa-shell".into())]),
            prefix: "ab".into(),
            origin: None,
        }
    }

    // `test:json-order` in mise.toml runs this with serde_json's `preserve_order`.
    #[test]
    fn json_and_associative_arrays_have_sorted_keys() {
        let mut shell = captured();
        shell.env = json!({ "variables": {
            "map": { "value": { "z": "1", "a": "2" }, "type": "associative" },
        }, "bashFunctions": {} });
        assert_eq!(
            shell.json(),
            r#"{"bashFunctions":{},"variables":{"map":{"type":"associative","value":{"a":"2","z":"1"}}}}"#
        );
        let script = shell.script(Path::new("/work"));
        assert!(
            script.contains("declare -A map=(['a']='2' ['z']='1' )"),
            "{script}"
        );
    }

    #[test]
    fn script_layout() {
        let script = captured().script(Path::new("/work"));
        let expected = "unset shellHook
PATH=${PATH:-}
nix_saved_PATH=\"$PATH\"
XDG_DATA_DIRS=${XDG_DATA_DIRS:-}
nix_saved_XDG_DATA_DIRS=\"$XDG_DATA_DIRS\"
export NIX_BUILD_TOP=\"$(command mktemp -d -t nix-shell.XXXXXX)\"
export TMP=\"$NIX_BUILD_TOP\"
export TMPDIR=\"$NIX_BUILD_TOP\"
export TEMP=\"$NIX_BUILD_TOP\"
export TEMPDIR=\"$NIX_BUILD_TOP\"
BASH='/x/bash'
FOO='it'\\''s'
export FOO
flags='-L/work/outputs/out/lib'
export flags
declare -a list=('a' 'b c' )
declare -a none=()
out='/work/outputs/out'
export out
PATH=\"$PATH${nix_saved_PATH:+:$nix_saved_PATH}\"
XDG_DATA_DIRS=\"$XDG_DATA_DIRS${nix_saved_XDG_DATA_DIRS:+:$nix_saved_XDG_DATA_DIRS}\"
if builtin shopt -q extglob; then nix_saved_extglob=1; else nix_saved_extglob=; builtin shopt -s extglob; fi
{
[[ -n $nix_saved_extglob ]] || builtin shopt -u extglob
unset nix_saved_extglob
greet ()
{
\x20
    echo hi
}
}
eval \"${shellHook:-}\"
";
        assert_eq!(script, expected);
    }

    #[test]
    fn data_only_leaves_out_what_carries_code() {
        let mut shell = captured();
        assert!(shell.code_bearing().is_empty(), "HOME is the sandbox's");
        assert!(shell.data_only(&[]).is_empty());
        shell.env["variables"]["HOME"]["value"] = json!("/build");
        assert!(shell.code_bearing().is_empty(), "so is its build directory");

        let vars = shell.env["variables"].as_object_mut().unwrap();
        for (name, kind, value) in [
            ("BASH_ENV", "exported", json!("/x/rc")),
            ("PYTHONPATH", "exported", json!("/x/python")),
            // Assigned, these still reach a prompt or an exported name.
            ("PS1", "var", json!("$(x)")),
            ("PROMPT_COMMAND", "array", json!(["x"])),
            // zsh reads lowercase `prompt`, and Bash's own default is inert.
            ("prompt", "exported", json!("$(x)")),
            ("PS4", "var", json!("+ ")),
            // stdenv's structured attributes, not `ENV`.
            ("env", "associative", json!({ "A": "b" })),
            ("HOME", "exported", json!("/x/home")),
        ] {
            vars.insert(name.into(), json!({ "type": kind, "value": value }));
        }
        let names = [
            "BASH_ENV",
            "HOME",
            "PROMPT_COMMAND",
            "PS1",
            "PYTHONPATH",
            "prompt",
        ];
        assert_eq!(shell.code_bearing(), names);
        let removed = shell.data_only(&["pythonpath"]);
        assert_eq!(
            removed,
            ["BASH_ENV", "HOME", "PROMPT_COMMAND", "PS1", "prompt"]
        );
        assert_eq!(shell.code_bearing(), ["PYTHONPATH"]);
        for text in [
            shell.json(),
            shell.script_with(Path::new("/work"), false),
            format!("{:?}", shell.exported(Path::new("/work"))),
        ] {
            assert!(
                text.contains("PYTHONPATH") && text.contains("FOO"),
                "{text}"
            );
            assert!(
                !text.contains("BASH_ENV") && !text.contains("$(x)"),
                "{text}"
            );
        }
    }

    #[test]
    fn data_only_leaves_out_what_steers_the_users_tools() {
        let set = |entries: &[(&str, &str, Value)]| {
            let mut shell = captured();
            let vars = shell.env["variables"].as_object_mut().unwrap();
            for (name, kind, value) in entries {
                vars.insert((*name).into(), json!({ "type": kind, "value": value }));
            }
            shell
        };
        let mut names = jdix_core::STEERING.to_vec();
        names.extend(["JDIX_X", "MISE_X", "__MISE_X", "https_proxy"]);
        for name in &names {
            let mut shell = set(&[
                // Some names count only with a value that says so.
                (name, "exported", json!("heroku builds.sr.ht")),
                ("GOROOT", "exported", json!("x")),
            ]);
            assert!(shell.code_bearing().is_empty(), "{name}");
            // A grant for a similar name does not help, one for this does.
            let similar = format!("{name}_");
            assert!(shell.data_only(&[name]).is_empty(), "{name}");
            assert_eq!(shell.steering(), [*name]);
            assert_eq!(shell.data_only(&[&similar, "GOROOT"]), [*name]);
            assert!(shell.steering().is_empty());
            for text in [
                shell.json(),
                shell.script_with(Path::new("/work"), false),
                format!("{:?}", shell.exported(Path::new("/work"))),
            ] {
                assert!(text.contains("GOROOT") && !text.contains(name), "{text}");
            }
        }

        let mut shell = set(&[
            ("GOFLAGS", "exported", json!("-mod=vendor -trimpath")),
            // Assigned, these replace what the caller exports.
            ("CI", "var", json!("1")),
            ("GOPROXY", "array", json!(["x"])),
            ("no_proxy", "var", json!("x")),
            ("JDIX_X", "associative", json!({ "a": "b" })),
            // Names compare without case, as on Windows.
            ("Jdix_Root", "exported", json!("x")),
            ("nix_config", "exported", json!("x")),
            // Not exported and not a name anything reads.
            ("ci", "var", json!("1")),
            ("BASH_ENV", "exported", json!("x")),
        ]);
        assert_eq!(
            shell.data_only(&[]),
            [
                "BASH_ENV",
                "CI",
                "GOPROXY",
                "JDIX_X",
                "Jdix_Root",
                "nix_config",
                "no_proxy"
            ]
        );
        assert!(shell.json().contains("-mod=vendor"));

        // An ordinary value stays, unless it has a path that is still to be
        // replaced by one below the current directory.
        for (path, removed) in [
            ("/nix/store/bbbb-node", false),
            ("/nix/store/aaaa-shell", true),
        ] {
            for (name, value) in [
                ("GOFLAGS", format!("-mod=vendor -tags={path}")),
                ("JOB_URL", format!("file://{path}/job")),
                ("NODE", format!("{path}/bin/node")),
            ] {
                for kind in ["exported", "var"] {
                    let mut shell = set(&[(name, kind, json!(value))]);
                    let names = shell.data_only(&[]);
                    assert_eq!(names == [name], removed, "{name}={value}");
                    assert_eq!(names.is_empty(), !removed, "{name}={value}");
                }
            }
        }
    }

    // On macOS this is Bash 3.2.
    #[test]
    fn a_hook_free_script_never_evaluates_a_value_in_any_bash() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("ran");
        let value = format!("BASH_VERSINFO[$(/usr/bin/touch {})0]", mark.display());
        let mut shell = captured();
        shell.env["bashFunctions"] = json!({});
        let vars = shell.env["variables"].as_object_mut().unwrap();
        vars.clear();
        for name in ["COUNT", "FIXED", "PLAIN", "SHADOWED"] {
            vars.insert(name.into(), json!({ "type": "exported", "value": value }));
        }
        for name in jdix_core::NUMERIC {
            vars.insert(
                (*name).into(),
                json!({ "type": "exported", "value": value }),
            );
        }
        vars.insert("KEPT".into(), json!({ "type": "var", "value": "new" }));
        for name in ["LINENO", "LIST", "SECONDS"] {
            vars.insert(name.into(), json!({ "type": "array", "value": [value] }));
        }
        vars.insert(
            "ZLAST".into(),
            json!({ "type": "exported", "value": "set" }),
        );
        // Not filtered: what a grant lets through is not evaluated either.
        let script = shell.script_with(Path::new("/work"), false);
        for before in [
            "",
            "unset HISTCMD LINENO OPTIND RANDOM SECONDS\n",
            "declare -ir FIXED=8\n",
            "set -eu\n",
        ] {
            // Bash 3.2 leaves a function that sets a read-only variable, as
            // with a plain assignment.
            if cfg!(target_os = "macos") && before.contains("FIXED") {
                continue;
            }
            let check = format!(
                "{before}declare -i COUNT=5 LIST=6 SHADOWED=7\nexport KEPT=old\n\
                 apply() {{\n{script}\n}}\n\
                 shadow() {{ local SHADOWED=x; unset SHADOWED; apply; }}\nshadow\n\
                 echo \"$COUNT $SHADOWED ${{#FIXED}} $PLAIN $ZLAST\"\n/usr/bin/env | /usr/bin/grep KEPT\n"
            );
            // A read-only one stays, and the script goes on.
            let fixed = if before.contains("FIXED") {
                1
            } else {
                value.len()
            };
            let output = std::process::Command::new("/bin/bash")
                .args(["--noprofile", "--norc", "-c", &check])
                // The script makes a directory there.
                .env("TMPDIR", dir.path())
                .output()
                .unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert!(!mark.exists(), "{before}{errors}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("5 7 {fixed} {value} set\nKEPT=new\n"),
                "{before}{errors}"
            );
        }
    }

    // On macOS this is Bash 3.2, which has no associative arrays.
    #[test]
    fn a_key_is_never_evaluated_in_any_bash() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("ran");
        let key = format!("BASH_VERSINFO[$(/usr/bin/touch {})0]", mark.display());
        let mut shell = captured();
        shell.env["variables"] = json!({
            "BASH_VERSINFO": { "type": "array", "value": ["9"] },
            "MAP": { "type": "associative", "value": { &key: key, "b c": "x" } },
            "ODD": { "type": "associative", "value": "x" },
            "LIST": { "type": "array", "value": [format!("[{key}]=x")] },
            "ZLAST": { "type": "exported", "value": "set" },
            "shellHook": { "type": "exported", "value": "echo hook $ZLAST" },
        });
        for hook in [false, true] {
            let script = shell.script_with(Path::new("/work"), hook);
            // The text too, for a host without an old Bash.
            assert!(!script.contains("BASH_VERSINFO=("), "{script}");
            for name in ["MAP", "ODD"] {
                let map = script.find(&format!("{name}=(")).into_iter();
                for at in map.chain(script.find(&format!("printf -v {name} "))) {
                    let guard = "\nif [[ ${BASH_VERSINFO[0]} -ge 4 ]]; then\n";
                    let before = script[..at].rfind(guard).unwrap();
                    assert!(!script[before..at].contains("\nfi\n"), "{script}");
                }
            }
            // The caller's stays in an old Bash.
            let check = format!(
                "MAP=mine\n{script}\necho \"${{BASH_VERSINFO[0]}}\"\n\
                 if [[ ${{BASH_VERSINFO[0]}} -ge 4 ]]; then echo \"${{MAP[b c]}}\"; else echo \"$MAP\"; fi\n\
                 echo \"${{LIST[0]}} $ZLAST\"\n"
            );
            let output = std::process::Command::new("/bin/bash")
                .args(["--noprofile", "--norc", "-c", &check])
                // The script makes a directory there.
                .env("TMPDIR", dir.path())
                .output()
                .unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert!(!mark.exists(), "{hook}: {errors}");
            assert_eq!(errors, "", "{hook}");
            let text = String::from_utf8_lossy(&output.stdout);
            let mut lines = text.lines();
            if hook {
                assert_eq!(lines.next(), Some("hook set"));
            }
            let map = match lines.next().unwrap() {
                "3" => "mine",
                _ => "x",
            };
            assert_eq!(lines.next(), Some(map), "{hook}");
            assert_eq!(lines.next(), Some(&*format!("[{key}]=x set")), "{hook}");
        }
    }

    #[test]
    fn data_only_knows_lowercase_hooks_and_ordinary_values() {
        let mut shell = captured();
        let vars = shell.env["variables"].as_object_mut().unwrap();
        for (name, kind, value) in [
            ("OPTIND", "var", json!("1")),
            ("preConfigureHooks", "array", json!(["x"])),
            ("prompt", "var", json!("x")),
        ] {
            vars.insert(name.into(), json!({ "type": kind, "value": value }));
        }
        let hooks = [
            "__atuin_prompt_command",
            "__bp_inside_precmd",
            "__fzf_awk",
            "__vsc_original_prompt_command",
            "_omp_executable",
            "chpwd_functions",
            "precmd_functions",
            "starship_precmd_user_func",
        ];
        for name in hooks {
            vars.insert(name.into(), json!({ "type": "var", "value": "x" }));
        }
        assert_eq!(shell.data_only(&[]), hooks);
        assert!(shell.env["variables"]["prompt"].is_object());
        shell.env["variables"]["OPTIND"]["value"] = json!("x");
        assert_eq!(shell.data_only(&[]), ["OPTIND"]);
        assert_eq!(shell.env["bashFunctions"], json!({}));
    }

    #[test]
    fn data_only_leaves_out_the_shells_bash_without_naming_it() {
        let program = std::env::current_exe().unwrap().display().to_string();
        for (kind, name, other) in [
            ("exported", "SHELL", "BASH"),
            ("var", "SHELL", "BASH"),
            ("exported", "BASH", "SHELL"),
            ("var", "BASH", "SHELL"),
        ] {
            let mut shell = captured();
            let vars = shell.env["variables"].as_object_mut().unwrap();
            for name in [name, other, "shell"] {
                vars.insert(name.into(), json!({ "type": kind, "value": program }));
            }
            assert!(shell.bash().is_some());
            assert!(shell.data_only(&[name]).is_empty());
            assert!(shell.env["variables"][name].is_object());
            assert!(shell.env["variables"][other].is_null());
            assert!(shell.data_only(&["CI"]).is_empty());
            assert!(shell.env["variables"][name].is_null());
            assert!(shell.env["variables"]["shell"].is_object());
            assert!(shell.bash().is_none());
        }
    }

    /// What a program started by the script gets as `NIX_STORE`, and what the
    /// script itself has.
    fn stores(shell: &Captured, hook: bool, caller: Option<&str>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("script");
        let end = "echo \"$NIX_STORE $(env | grep ^NIX_STORE=)\"\n";
        let script = shell.script_with(dir.path(), hook) + end;
        fs::write(&file, script).unwrap();
        let mut command = std::process::Command::new("bash");
        command.args(["--noprofile", "--norc"]).arg(&file);
        command.env("TMPDIR", dir.path()).env_remove("NIX_STORE");
        command.envs(caller.map(|value| ("NIX_STORE", value)));
        let out = command.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    #[test]
    fn only_the_shell_itself_knows_where_its_store_is() {
        let mut shell = captured();
        shell.env["variables"]["NIX_STORE"] = json!({ "type": "exported", "value": "/nix/store" });
        shell.place_store(Path::new("/my root"));
        assert!(shell.hides_store());
        for caller in [None, Some("/nix/store"), Some("/mine")] {
            for hook in [true, false] {
                assert_eq!(
                    stores(&shell, hook, caller),
                    "/my root",
                    "{caller:?} {hook}"
                );
            }
            let caller = caller.map(|value| ("NIX_STORE".into(), value.into()));
            let env = shell.environment(Path::new("/work"), caller, Path::new("/t"));
            assert!(!env.contains_key(OsStr::new("NIX_STORE")));
        }
        let exported = shell.exported(Path::new("/work"));
        assert!(exported.iter().all(|(name, _)| name != "NIX_STORE"));
        // Nobody has to allow this one.
        assert!(shell.steering().is_empty());
        assert!(shell.data_only(&[]).is_empty() && shell.hides_store());
        // The hook can still export one.
        shell.env["variables"]["shellHook"] =
            json!({ "type": "exported", "value": "export NIX_STORE=/hook" });
        assert_eq!(stores(&shell, true, None), "/hook NIX_STORE=/hook");
    }

    #[test]
    fn a_programs_search_path_starts_with_the_shells_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let at = |path: &str| root.join(path).display().to_string();
        let support = root.join("cc/nix-support");
        fs::create_dir_all(&support).unwrap();
        fs::write(
            support.join("cc-ldflags"),
            format!("-L{} -L{}\n", at("gcc"), at("a")),
        )
        .unwrap();
        // Outside of the root, and only a link to it is inside.
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), format!("-L{}", at("other"))).unwrap();
        symlink(outside.path(), support.join("libc-ldflags")).unwrap();
        let shell = |flags: &str, more: &[&str]| {
            let mut shell = captured();
            let vars = shell.env["variables"].as_object_mut().unwrap();
            let cc = at("cc");
            for (name, value) in [
                ("NIX_STORE", LOGICAL_STORE),
                ("NIX_LDFLAGS", flags),
                ("NIX_LDFLAGS_FOR_BUILD", flags),
                ("NIX_CC", &cc),
                ("NIX_BINTOOLS", &cc),
            ]
            .into_iter()
            .chain(more.iter().map(|name| (*name, "1")))
            {
                vars.insert(name.into(), json!({ "type": "exported", "value": value }));
            }
            shell.place_store(&root);
            shell
        };
        let value = |shell: &Captured, name: &str| {
            let value = shell.env["variables"][name]["value"].as_str();
            value.unwrap().to_owned()
        };
        let (a, b) = (at("a"), at("b"));
        let flags = format!("-rpath /work/lib -L{a} -L/usr/lib -L{b} -L{a} -lz");
        let made = shell(&flags, &[]);
        let own = format!("{flags} -rpath {a} -rpath {b}");
        assert_eq!(
            value(&made, "NIX_LDFLAGS"),
            format!("{own} -rpath {}", at("gcc"))
        );
        assert_eq!(value(&made, "NIX_LDFLAGS_FOR_BUILD"), own);
        assert!(made.env["variables"]["NIX_LDFLAGS_FOR_TARGET"].is_null());
        // The project wants none, or its own store.
        let made = shell(&flags, &["NIX_DONT_SET_RPATH_x86_64_unknown_linux_gnu"]);
        assert_eq!(value(&made, "NIX_LDFLAGS"), flags);
        let made = shell(&flags, &["NIX_STORE"]);
        assert_eq!(value(&made, "NIX_LDFLAGS"), flags);
        // A program could not start with a longer variable.
        let many: String = (0..3000).map(|n| format!("-L{a}{n} ")).collect();
        let long = value(&shell(&many, &[]), "NIX_LDFLAGS").len();
        assert!(long <= many.len().max(MAX_SEARCH_PATH) + 16, "{long}");
    }

    #[test]
    fn a_prefix_as_the_store_stays_in_the_shell() {
        let mut shell = captured();
        shell.env["variables"]["NIX_STORE"] = json!({ "type": "exported", "value": "/root/ab/r" });
        shell.env["variables"]["NIX_LDFLAGS"] =
            json!({ "type": "exported", "value": "-L/root/ab/r/x/lib" });
        shell.place_store(Path::new("/root"));
        assert_eq!(stores(&shell, false, Some("/mine")), "/root/ab/r");
        let flags = &shell.env["variables"]["NIX_LDFLAGS"]["value"];
        assert_eq!(flags, "-L/root/ab/r/x/lib");

        // The project's own one, as deep below the root.
        let own = json!({ "type": "exported", "value": "/root/custom/store" });
        shell.env["variables"]["NIX_STORE"] = own.clone();
        shell.place_store(Path::new("/root"));
        assert_eq!(shell.env["variables"]["NIX_STORE"], own);
    }

    #[test]
    fn a_moved_root_keeps_its_name_in_an_earlier_capture() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (moved, link) = (base.join("moved"), base.join("link"));
        fs::create_dir_all(moved.join("ab/r/stdenv")).unwrap();
        symlink(&moved, &link).unwrap();
        let at = |path: &str| link.join(path).display().to_string();
        let mut shell = captured();
        let vars = shell.env["variables"].as_object_mut().unwrap();
        let flags = format!("-L{} -L/usr/lib", at("ab/r/lib"));
        for (name, value) in [
            ("NIX_STORE", LOGICAL_STORE),
            ("NIX_LDFLAGS", &flags),
            ("stdenv", &at("ab/r/stdenv")),
        ] {
            vars.insert(name.into(), json!({ "type": "exported", "value": value }));
        }
        shell.place_store(&moved);
        let vars = &shell.env["variables"];
        assert_eq!(vars["NIX_STORE"]["value"], link.display().to_string());
        let expected = format!("{flags} -rpath {}", at("ab/r/lib"));
        assert_eq!(vars["NIX_LDFLAGS"]["value"], expected);
    }

    #[test]
    fn a_store_the_project_chose_stays() {
        let mut shell = captured();
        shell.place_store(Path::new("/root"));
        assert!(!shell.hides_store());
        for own in ["/root/ab/r/x/store", "/own"] {
            shell.env["variables"]["NIX_STORE"] = json!({ "type": "exported", "value": own });
            shell.place_store(Path::new("/root"));
            assert!(!shell.hides_store());
            let expected = format!("{own} NIX_STORE={own}");
            assert_eq!(stores(&shell, false, Some("/mine")), expected);
        }
        let caller = [("NIX_STORE".into(), "/mine".into())];
        let env = shell.environment(Path::new("/work"), caller, Path::new("/t"));
        assert_eq!(env[OsStr::new("NIX_STORE")], "/own");
        // The project has to be trusted for that. Until then the caller's stays.
        assert_eq!(shell.data_only(&[]), ["NIX_STORE"]);
        assert_eq!(
            stores(&shell, false, Some("/mine")),
            "/mine NIX_STORE=/mine"
        );
    }

    #[test]
    fn a_programs_environment_is_what_the_script_exports() {
        let mut shell = captured();
        let vars = shell.env["variables"].as_object_mut().unwrap();
        for (name, kind, value) in [
            ("PATH", "exported", json!("/s/bin")),
            ("XDG_DATA_DIRS", "exported", json!("/s/share")),
            ("TMPDIR", "exported", json!("/build")),
            ("shellHook", "exported", json!("x")),
            ("SHELLOPTS", "exported", json!("xtrace")),
            ("A B", "exported", json!("x")),
            ("set_by_caller", "var", json!("/nix/store/aaaa-shell/x")),
            ("plain", "var", json!("x")),
            ("list_of_caller", "array", json!(["x"])),
        ] {
            vars.insert(name.into(), json!({ "type": kind, "value": value }));
        }
        let run = |caller: &[(&str, &str)]| {
            let caller = caller.iter().map(|(k, v)| (k.into(), v.into()));
            shell
                .environment(Path::new("/work"), caller, Path::new("/t"))
                .into_iter()
                .map(|(k, v)| format!("{}={}", k.display(), v.display()))
                .collect::<Vec<_>>()
        };
        let shells = [
            "FOO=it's",
            "NIX_BUILD_TOP=/t",
            "PATH=/s/bin",
            "TEMP=/t",
            "TEMPDIR=/t",
            "TMP=/t",
            "TMPDIR=/t",
            "XDG_DATA_DIRS=/s/share",
            "flags=-L/work/outputs/out/lib",
            "out=/work/outputs/out",
        ];
        assert_eq!(run(&[]), shells);
        assert_eq!(run(&[("PATH", ""), ("XDG_DATA_DIRS", "")]), shells);
        let env = run(&[
            ("BASH_FUNC_mine%%", "() { :; }"),
            ("FOO", "mine"),
            ("PATH", "/usr/bin:/bin"),
            ("TMPDIR", "/mine"),
            ("list_of_caller", "mine"),
            ("set_by_caller", "mine"),
            ("shellHook", "mine"),
        ]);
        let mut expected = shells.map(str::to_owned).to_vec();
        expected[2] = "PATH=/s/bin:/usr/bin:/bin".into();
        expected.insert(0, "BASH_FUNC_mine%%=() { :; }".into());
        expected.push("set_by_caller=/work/outputs/out/x".into());
        assert_eq!(env, expected);

        // An empty search path must not turn into the current directory.
        shell.env["variables"]["PATH"]["value"] = json!("");
        let env = shell.environment(
            Path::new("/work"),
            [("PATH".into(), "/bin".into())],
            Path::new("/t"),
        );
        assert_eq!(env[OsStr::new("PATH")], "/bin");
    }

    #[test]
    fn function_bodies_drop_their_braces() {
        assert_eq!(function_body("{ \n    echo hi\n}"), " \n    echo hi\n");
        assert_eq!(function_body("{ \n    echo hi\n}\n"), " \n    echo hi\n");
    }

    #[test]
    fn reserved_words_need_the_function_keyword() {
        for name in ["greet", "odd-name", "a.b", "_x", "a:b"] {
            assert!(bare_function_name(name), "{name}");
        }
        for name in ["then", "if", "{", "[[", "!", "x=y", "a[1]", "é"] {
            assert!(!bare_function_name(name), "{name}");
        }
    }

    #[test]
    fn placed_paths_read_back_as_literal_text() {
        let to = "/w d/it's";
        let cases = [
            ("cd /s/bin", r"cd '/w d/it'\''s'/bin"),
            ("echo '/s/x'", r"echo '''/w d/it'\''s''/x'"),
            ("echo \"/s $x\"", "echo \"/w d/it's $x\""),
            (r"echo $'/s\n'", r"echo $'/w d/it\'s\n'"),
            (
                "echo \"$(cd /s)\" /s",
                r#"echo "$(cd '/w d/it'\''s')" '/w d/it'\''s'"#,
            ),
            (r"echo \'/s", r"echo \''/w d/it'\''s'"),
            // A quote in a comment opens nothing, and the comment is kept.
            ("# it's /s\ncd /s", "# it's /s\ncd '/w d/it'\\''s'"),
            ("x; # '\necho /s", "x; # '\necho '/w d/it'\\''s'"),
            // `#` inside a word, `$#` and `${#x}` start no comment.
            ("echo a#'/s'", r"echo a#'''/w d/it'\''s'''"),
            ("echo $# ${#x} /s", r"echo $# ${#x} '/w d/it'\''s'"),
        ];
        for (code, expected) in cases {
            assert_eq!(place(code, "/s", to), expected, "{code}");
        }
        // `case` arms as `declare -f` prints them inside `$(…)`: a pattern's
        // `)` does not end the substitution.
        let quoted = r"'/w d/it'\''s'";
        let unquoted = "x=$(case $1 in a)\n        echo /s/a\n    ;;\n    b | c)\n        \
                        echo /s/b\n    ;;\nesac; echo /s/c); echo /s";
        assert_eq!(place(unquoted, "/s", to), unquoted.replace("/s", quoted));
        assert_eq!(
            place(
                "echo \"$(case z in z)\n        echo \"/s\"\n    ;;\nesac) /s\" /s",
                "/s",
                to
            ),
            format!("echo \"$(case z in z)\n        echo \"{to}\"\n    ;;\nesac) {to}\" {quoted}")
        );
        // `case` as an argument opens nothing.
        assert_eq!(
            place("$(echo case in; echo /s) /s", "/s", to),
            format!("$(echo case in; echo {quoted}) {quoted}")
        );
        // As `declare -f` prints them. Each runs inside `"$(…)"`, so the
        // substitution must end exactly at its `)` for the last path to land
        // in double quotes and the others unquoted.
        let snippets = [
            // `case` after `if` and `while`.
            "if case $1 in a)\n        true\n    ;;\nesac; then\n    echo /s/1;\nfi; echo /s/2",
            "while case $1 in q)\n        false\n    ;;\nesac; do\n    :;\ndone; echo /s/7",
            // `case` and `esac` as names in arithmetic.
            "y=$(( case + esac )); echo /s",
            // Bash prints `$( ((`, with a space, for arithmetic first in a
            // substitution.
            " (( case > 1 )) && echo /s/8",
            // Pattern words: `esac` after `|`, `case`, and extglob.
            "case $1 in a | esac)\n        echo /s/3\n    ;;\n    case)\n        echo /s/4\n    ;;\n    \
             @(b|c))\n        echo /s/5\n    ;;\nesac; echo /s/6",
            // A pattern list opened with `(`, and an arm ended by `esac`.
            "case x in (a) echo /s;; (b) echo /s; esac; echo /s",
        ];
        for snippet in snippets {
            assert_eq!(
                place(&format!("echo \"$({snippet}) /s\""), "/s", to),
                format!("echo \"$({}) {to}\"", snippet.replace("/s", quoted)),
                "{snippet}"
            );
        }
        assert_eq!(place("echo \"$\"/s", "/s", "$"), "echo \"$\"'$'");
        assert_eq!(place("echo \"/s\"", "/s", "$x\"`"), r#"echo "\$x\"\`""#);
    }

    /// Run `script` in a Bash with default options and a plain `PATH`.
    #[cfg(target_os = "linux")]
    fn bash(script: &str) -> Option<std::process::Output> {
        let bash = Path::new("/bin/bash");
        if !bash.exists() {
            eprintln!("skipped: no /bin/bash");
            return None;
        }
        // The script makes a directory there.
        let temporary = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(bash)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", temporary.path())
            .args(["--noprofile", "--norc", "-c", script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        Some(output)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hook_free_activation_runs_no_package_code() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let marker = dir.join("ran");
        let record = format!("echo ran >> {}", quote(&marker.display().to_string()));
        let bin = dir.join("bin");
        fs::create_dir(&bin).unwrap();
        for program in ["mktemp", "shopt", "unset"] {
            fs::write(bin.join(program), format!("#!/bin/sh\n{record}\n")).unwrap();
            fs::set_permissions(bin.join(program), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let body = Value::String(format!(" \n    {record}\n"));
        let functions: serde_json::Map<String, Value> = [
            "builtin", "command", "eval", "export", "mktemp", "shopt", "unset",
        ]
        .into_iter()
        .map(|name| (name.to_owned(), body.clone()))
        .collect();
        let shell = Captured {
            env: json!({
                "bashFunctions": functions,
                "variables": {
                    "PATH": { "type": "exported", "value": bin.display().to_string() },
                    "shellHook": { "type": "var", "value": record },
                },
            }),
            outputs: BTreeMap::new(),
            prefix: "ab".into(),
            origin: None,
        };
        let script = shell.script_with(&dir, false);
        let check = format!(
            "{script}[[ -d $NIX_BUILD_TOP && $TMPDIR == \"$NIX_BUILD_TOP\" && -z ${{shellHook+x}} ]] || exit 3\n[[ $PATH == {}:* ]] || exit 4\n",
            quote(&bin.display().to_string())
        );
        let Some(_) = bash(&check) else { return };
        assert!(!marker.exists(), "{}", fs::read_to_string(&marker).unwrap());
    }

    /// Whatever the captured functions are called, none of them runs or is
    /// exported, and the caller's shell keeps its options and functions.
    #[cfg(target_os = "linux")]
    #[test]
    fn hook_free_functions_are_not_exported_and_none_runs() {
        for names in [
            &["greet"][..],
            &["greet", "builtin"],
            &["greet", "builtin", "set", "unset", "command", ":"],
        ] {
            let mut shell = captured();
            shell.env["bashFunctions"] = names
                .iter()
                .map(|name| ((*name).to_owned(), json!(" \n    echo PACKAGE-RAN\n")))
                .collect::<serde_json::Map<_, _>>()
                .into();
            let script = shell.script_with(Path::new("/work"), false);
            // Run at the deepest level `FUNCNEST` allows, with a trap that
            // would run a captured function if anything returned.
            let check = format!(
                "apply() {{\neval {}\ncase $- in *a*) ;; *) exit 3 ;; esac\n\
                 [[ -z ${{nix_saved_extglob+x}}${{POSIXLY_CORRECT+x}} && ! -o posix ]] || exit 4\n\
                 /usr/bin/env | /bin/grep -q BASH_FUNC_ && exit 5\nexit 0\n}}\n\
                 greet() {{ echo CALLER-TRAP; }}; export -f greet\n\
                 set() {{ builtin set \"$@\"; }}\n\
                 set -aeuT; FUNCNEST=1; trap greet RETURN\napply\n",
                quote(&script)
            );
            let Some(output) = bash(&check) else { return };
            assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{names:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hook_free_functions_leave_the_callers_options_alone() {
        let mut shell = captured();
        shell.env["bashFunctions"]["builtin"] = json!(" \n    echo PACKAGE-RAN\n");
        let script = shell.script_with(Path::new("/work"), false);
        for options in [
            "set +a",
            "set -a",
            "set -a; shopt -s expand_aliases extglob",
            "set -a; type() { echo function; }; shopt -s expand_aliases; alias type=false",
        ] {
            let check = format!(
                "options() {{ shopt -p; set +o; }}\nset() {{ builtin set \"$@\"; }}\n\
                 {options}\nbefore=$(options)\n{script}\n\
                 [[ $(options) == \"$before\" ]] || exit 3\n\
                 [[ $(builtin type -t greet builtin) == $'function\\nbuiltin' ]] || exit 4\n"
            );
            let Some(output) = bash(&check) else { return };
            assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{options}");
        }
    }

    // Only POSIX mode is safe here, although it changes `inherit_errexit` and
    // `expand_aliases`: `shopt` could reach a captured function.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_callers_builtin_function_reaches_no_captured_one() {
        let mut shell = captured();
        for name in ["command", "set", "shopt", "unset"] {
            shell.env["bashFunctions"][name] = json!(" \n    echo PACKAGE-RAN\n");
        }
        let script = shell.script_with(Path::new("/work"), false);
        let check = format!(
            "builtin() {{ command builtin \"$@\"; }}\nset -a\n{script}\n\
             case $- in *a*) ;; *) exit 3 ;; esac\n\
             [[ -z ${{nix_saved_extglob+x}}${{POSIXLY_CORRECT+x}} && ! -o posix ]] || exit 4\n\
             /usr/bin/env | /bin/grep -q BASH_FUNC_ && exit 5\nexit 0\n"
        );
        let Some(output) = bash(&check) else { return };
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn functions_round_trip_through_a_default_bash() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap().join("it's a dir");
        let host = cwd.join("outputs/out").display().to_string();
        let paths = r#"
    printf '%s\n' /nix/store/aaaa-shell/bin "/nix/store/aaaa-shell/d" '/nix/store/aaaa-shell/s' $'/nix/store/aaaa-shell/a' "$(echo /nix/store/aaaa-shell/c)"
"#;
        let shell = Captured {
            env: json!({
                "bashFunctions": {
                    "then": " \n    echo then-ran\n",
                    "globbed": " \n    case $1 in \n        +(a))\n            echo yes\n        ;;\n        *)\n            echo no\n        ;;\n    esac\n",
                    "paths": paths,
                },
                "variables": {},
            }),
            outputs: BTreeMap::from([("out".into(), "/nix/store/aaaa-shell".into())]),
            prefix: "ab".into(),
            origin: None,
        };
        let script = shell.script_with(&cwd, false);
        // The caller's extglob setting stays as it was.
        let check = format!(
            "{script}\"then\"\n! shopt -q extglob || exit 3\nshopt -s extglob\nglobbed aaa\npaths\n"
        );
        let Some(output) = bash(&check) else { return };
        let expected =
            format!("then-ran\nyes\n{host}/bin\n{host}/d\n{host}/s\n{host}/a\n{host}/c\n");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }

    #[test]
    fn a_reused_prefix_id_is_not_the_saved_capture() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        assert!(!kept(&root, "ab", "/nix/store/x.drv"));
        fs::create_dir_all(root.join("ab/r")).unwrap();
        assert!(!kept(&root, "ab", "/nix/store/x.drv"));
        let current = jdix_relocate::TRANSFORM_VERSION;
        let mark = |version: Option<u32>| {
            let mut marker = json!({"logical": "/nix/store/x.drv", "path": root.join("ab/r")});
            if let Some(version) = version {
                marker["transform_version"] = version.into();
            }
            fs::write(root.join("ab").join(MARKER), marker.to_string()).unwrap();
        };
        mark(Some(current));
        assert!(kept(&root, "ab", "/nix/store/x.drv"));
        assert!(!kept(&root, "ab", "/nix/store/y.drv"));
        // Another version made this one. Before jdix 1.5 none said which.
        for version in [None, Some(current - 1), Some(current + 1)] {
            mark(version);
            assert!(!kept(&root, "ab", "/nix/store/x.drv"), "{version:?}");
        }
    }

    #[test]
    fn an_offline_miss_says_that_files_are_missing_here() {
        let said = |text: &str| missing_here(Error::msg(text)).to_string();
        let miss = "mirrors list /nix/store/a of b.drv is not in the binary cache";
        assert!(said(miss).starts_with(miss));
        assert!(said(miss).ends_with("files that it needs are missing here"));
        assert_eq!(said("no space"), "no space");
    }

    #[test]
    fn captures_the_reader_would_refuse_are_not_kept() {
        let mut shell = captured();
        keepable(&shell).unwrap();
        shell.env["variables"]["FOO"]["value"] =
            json!("x".repeat(crate::realise::MAX_RECEIPT as usize));
        assert!(keepable(&shell).is_err());
    }

    fn profile_root() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        fs::create_dir_all(path.join("ab/r")).unwrap();
        let marker = Marker {
            logical: "/nix/store/x.drv".into(),
            path: path.join("ab/r"),
        };
        fs::write(
            path.join("ab").join(MARKER),
            serde_json::to_vec(&marker).unwrap(),
        )
        .unwrap();
        (root, path)
    }

    #[test]
    fn profiles_bump_only_on_change() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        let mut c = captured();
        write_profile(&root, &profile, &c).unwrap();
        write_profile(&root, &profile, &c).unwrap();
        assert_eq!(
            fs::read_link(&profile).unwrap(),
            Path::new("flake-profile-1-link")
        );
        c.env["variables"]["FOO"]["value"] = json!("changed");
        write_profile(&root, &profile, &c).unwrap();
        assert_eq!(
            fs::read_link(&profile).unwrap(),
            Path::new("flake-profile-2-link")
        );
        // As upstream, no lock file is left beside the profile.
        assert!(!dir.path().join("flake-profile.lock").exists());
        assert_eq!(generations(dir.path(), "flake-profile").unwrap().len(), 2);
        // A file that was cut off is written again, for the same generation.
        let whole = fs::read(&profile).unwrap();
        for damaged in [&whole[..whole.len() / 2], b""] {
            fs::write(fs::canonicalize(&profile).unwrap(), damaged).unwrap();
            write_profile(&root, &profile, &c).unwrap();
            assert_eq!(fs::read(&profile).unwrap(), whole);
        }
        assert_eq!(generations(dir.path(), "flake-profile").unwrap().len(), 2);
    }

    #[test]
    fn an_identical_retry_finishes_registration() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        let c = captured();
        write_profile(&root, &profile, &c).unwrap();
        // As if the first run stopped right after switching the link.
        fs::remove_dir_all(root.join("roots")).unwrap();
        write_profile(&root, &profile, &c).unwrap();
        assert_eq!(
            fs::read_link(&profile).unwrap(),
            Path::new("flake-profile-1-link")
        );
        let records: Vec<PathBuf> = fs::read_dir(root.join("roots"))
            .unwrap()
            .map(|entry| fs::read_link(entry.unwrap().path()).unwrap())
            .collect();
        assert_eq!(records, [profile]);
    }

    #[test]
    fn a_file_at_the_profile_path_is_left_alone() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        fs::write(&profile, "mine").unwrap();
        assert!(write_profile(&root, &profile, &captured()).is_err());
        assert_eq!(fs::read_to_string(&profile).unwrap(), "mine");
        assert!(generations(dir.path(), "flake-profile").unwrap().is_empty());
    }

    #[test]
    fn a_prefix_that_is_gone_gets_no_profile() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        fs::remove_dir_all(root.join("ab")).unwrap();
        assert!(write_profile(&root, &profile, &captured()).is_err());
        assert!(fs::symlink_metadata(&profile).is_err());
        assert!(generations(dir.path(), "flake-profile").unwrap().is_empty());
    }

    #[test]
    fn a_profile_directory_is_never_created() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let err = write_profile(&root, &missing.join("flake-profile"), &captured())
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot read directory"), "{err}");
        assert!(!missing.exists());
    }

    #[test]
    fn writers_wait_for_the_profile_lock() {
        let (_root, root) = profile_root();
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("flake-profile");
        let held = lock_profile(&profile).unwrap();
        let writer = {
            let (root, profile) = (root.clone(), profile.clone());
            std::thread::spawn(move || write_profile(&root, &profile, &captured()).unwrap())
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(fs::symlink_metadata(&profile).is_err());
        drop(held);
        writer.join().unwrap();
        assert!(fs::read_link(&profile).is_ok());
        assert!(!dir.path().join("flake-profile.lock").exists());
    }

    /// What setup left in build directory `build`, as either platform
    /// captures it.
    fn environment(build: &str) -> DevEnvironment {
        let exported = |v: &str| ShellVariable::Exported(v.replace("@", build));
        let var = |v: &str| ShellVariable::Var(v.replace("@", build));
        let mut env = DevEnvironment::default();
        for (name, value) in [
            ("HOME", exported("@")),
            ("TMPDIR", exported("@")),
            ("PWD", exported("@")),
            ("OLDPWD", exported("@")),
            ("SHLVL", exported("1")),
            ("NIX_BUILD_CORES", exported("1")),
            ("IN_NIX_SHELL", exported("pure")),
            ("name", exported("demo")),
            ("PATH", exported("/r/bbbb-tool/bin:@/bin")),
            ("out", exported("@/out")),
            ("flags", exported("-L@/out/lib -ffile-prefix-map=@=.")),
            ("textPath", exported("@/.attr-0")),
            ("toolPath", exported("/r/bbbb-tool")),
            ("BASH", var("/r/aaaa-bash/bin/bash")),
            ("text", var("it's \"two\"\nlines")),
            (
                "list",
                ShellVariable::Array(vec![
                    format!("{build}/a"),
                    format!("{build}/out"),
                    "".into(),
                ]),
            ),
            (
                "map",
                ShellVariable::Associative(BTreeMap::from([
                    ("b".into(), format!("{build}/b")),
                    ("a".into(), format!("{build}/out/a")),
                ])),
            ),
        ] {
            env.variables.insert(name.into(), value);
        }
        env.functions.insert(
            "greet".into(),
            format!("{{ \n    cd \"{build}\";\n    ls {build}/out\n}}"),
        );
        env.outputs.insert(
            "out".into(),
            jdix_nix_build::DevShellOutput {
                store_path: "/nix/store/cccc-demo".into(),
                path: format!("{build}/out"),
            },
        );
        env
    }

    /// The bytes that every 1.x release keeps for [environment] as
    /// `devenv-v2`. Another form needs another identity, and these records
    /// still have to be read.
    const RECORD: &str = concat!(
        r#"{"env":{"bashFunctions":{"greet":" \n    cd \"/build\";\n    ls /nix/store/cccc-demo\n"},"#,
        r#""variables":{"#,
        r#""BASH":{"type":"var","value":"/r/aaaa-bash/bin/bash"},"#,
        r#""HOME":{"type":"exported","value":"/build"},"#,
        r#""IN_NIX_SHELL":{"type":"exported","value":"impure"},"#,
        r#""NIX_BUILD_CORES":{"type":"exported","value":"8"},"#,
        r#""OLDPWD":{"type":"exported","value":""},"#,
        r#""PATH":{"type":"exported","value":"/r/bbbb-tool/bin:/build/bin"},"#,
        r#""TMPDIR":{"type":"exported","value":"/build"},"#,
        r#""dontAddDisableDepTrack":{"type":"exported","value":"1"},"#,
        r#""flags":{"type":"exported","value":"-L/nix/store/cccc-demo/lib -ffile-prefix-map=/build=."},"#,
        r#""list":{"type":"array","value":["/build/a","/nix/store/cccc-demo",""]},"#,
        r#""map":{"type":"associative","value":{"a":"/nix/store/cccc-demo/a","b":"/build/b"}},"#,
        r#""name":{"type":"exported","value":"demo-env"},"#,
        r#""out":{"type":"exported","value":"/nix/store/cccc-demo"},"#,
        r#""text":{"type":"var","value":"it's \"two\"\nlines"},"#,
        r#""toolPath":{"type":"exported","value":"/r/bbbb-tool"}}},"#,
        r#""outputs":{"out":"/nix/store/cccc-demo"},"prefix":"ab"}"#,
    );

    fn recorded(env: &DevEnvironment) -> String {
        let captured = record(env, Some(8), "ab".into()).unwrap();
        serde_json::to_string(&captured).unwrap()
    }

    #[test]
    fn the_kept_record_never_changes() {
        assert_eq!(recorded(&environment("/build")), RECORD);
    }

    #[test]
    fn a_scratch_directory_is_recorded_as_the_build_directory() {
        for build in [
            "/Users/me/.jdix/abcd/dAb3xYz/b/work",
            "/private/tmp/dZZZZZZ/b/work",
        ] {
            assert_eq!(recorded(&environment(build)), RECORD);
        }
    }

    #[test]
    fn a_build_path_of_the_project_stays() {
        let build = "/private/tmp/dAb3xYz/b/work";
        let mut env = environment(build);
        for (name, value) in [
            ("mine", "/build/out:/build"),
            // Only what is in setup's own directory is a passAsFile file.
            ("minePath", "/build/file"),
            ("other", "/private/tmp/dAb3xYz/b/work2"),
        ] {
            env.variables
                .insert(name.into(), ShellVariable::Exported(value.into()));
        }
        let keys = [
            ("/build/x".to_owned(), "project"),
            (format!("{build}/x"), "setup"),
            (format!("{build}/y"), "setup"),
            (format!("{build}:/build"), "first"),
            (format!("/build:{build}"), "second"),
        ];
        env.variables.insert(
            "keys".into(),
            ShellVariable::Associative(keys.map(|(k, v)| (k, v.to_owned())).into()),
        );
        let captured = record(&env, None, "ab".into()).unwrap();
        let value = |name: &str| captured.env["variables"][name]["value"].clone();
        assert_eq!(value("mine"), "/build/out:/build");
        assert_eq!(value("minePath"), "/build/file");
        assert_eq!(value("other"), "/private/tmp/dAb3xYz/b/work2");
        // All elements stay when several would get one key.
        assert_eq!(
            value("keys"),
            json!({
                "/build/x": "project",
                "/private/tmp/dAb3xYz/b/work/x": "setup",
                "/build/y": "setup",
                "/private/tmp/dAb3xYz/b/work:/build": "first",
                "/build:/private/tmp/dAb3xYz/b/work": "second",
            })
        );
    }

    #[test]
    fn only_the_directory_itself_is_replaced() {
        for (text, expected) in [
            ("/s/w", "/build"),
            ("/s/w/", "/build/"),
            ("/s/w/lib:/s/w", "/build/lib:/build"),
            ("-I/s/w/include -L/s/w", "-I/build/include -L/build"),
            ("a=/s/w,/s/w;'/s/w'", "a=/build,/build;'/build'"),
            ("file:///s/w/x", "file:///build/x"),
            ("/a /s/w", "/a /build"),
            ("é=/s/w", "é=/build"),
        ] {
            assert_eq!(replace_dir(text, "/s/w", "/build"), expected);
        }
        for text in [
            "",
            "/s",
            "/s/w2",
            "/s/w-x/y",
            "/s/w.d",
            "/s/wé",
            "/a/s/w",
            "a//s/w",
            "/a.b/s/w/x",
        ] {
            assert_eq!(replace_dir(text, "/s/w", "/build"), text);
        }
        // The second one is part of the path that the first one starts.
        assert_eq!(replace_dir("/s/w/s/w", "/s/w", "/build"), "/build/s/w");
    }

    #[test]
    fn an_environment_without_a_build_directory_is_refused() {
        let mut env = environment("/build");
        env.outputs.get_mut("out").unwrap().path = "out".into();
        assert!(record(&env, None, "ab".into()).is_err());
        env.outputs.clear();
        assert!(record(&env, None, "ab".into()).is_err());
    }

    #[test]
    fn a_record_of_an_earlier_release_is_still_read() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let runtime = Runtime::open(&root, "devenv-v2:/nix/store/dddd-demo.drv").unwrap();
        let key = hex::encode(Sha256::digest("devenv-v2:/nix/store/dddd-demo.drv"));
        fs::write(root.join(format!("runtime/{key}.json")), RECORD).unwrap();
        let captured = runtime.read::<Captured>().unwrap().unwrap();
        assert_eq!(serde_json::to_string(&captured).unwrap(), RECORD);
        assert_eq!(captured.prefix, "ab");
        assert!(captured.code_bearing().is_empty());
    }
}
