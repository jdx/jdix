//! Fixed-output builders with network access that may get Go modules.
//!
//! jdix checks the modules that it gets itself against the user's Go settings.
//! What another builder asks for is unknown, and it sees none of `GOPRIVATE`
//! and the like. So it does not start if these settings keep any name private.
//! It is better to take one builder too many for one that has Go than to miss
//! one: the first only fails with an error.
//!
//! None of that finds every Go, so any other builder gets [NO_DOWNLOADS] then. A
//! script can still override those.
use super::store::mounts::resolve;
use super::{Derivation, STORE};
use crate::{BuildError, GoSettings, LocalObject};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

/// Variables that only concern Go and where it gets modules from. `GOOS` and
/// `GOARCH` are also used without Go.
const VARIABLES: [&str; 16] = [
    "GO111MODULE",
    "GOCACHE",
    "GOENV",
    "GOFLAGS",
    "GOINSECURE",
    "GOMODCACHE",
    "GONOPROXY",
    "GONOSUMDB",
    "GOPATH",
    "GOPRIVATE",
    "GOPROXY",
    "GOROOT",
    "GOSUMDB",
    "GOTOOLCHAIN",
    "GOVCS",
    "GOWORK",
];

/// Commands of `go` that may get modules.
const COMMANDS: [&str; 14] = [
    "build",
    "env",
    "fix",
    "generate",
    "get",
    "install",
    "list",
    "mod",
    "run",
    "telemetry",
    "test",
    "tool",
    "vet",
    "work",
];

/// Where programs are below a store object, also those of an unpacked archive
/// or package of Go.
const PROGRAMS: [&str; 12] = [
    "bin",
    "go/bin",
    "go-sdk/bin",
    "lib/go/bin",
    "libexec/bin",
    "opt/go/bin",
    "sdk/go/bin",
    "share/go/bin",
    "usr/bin",
    "usr/lib/go/bin",
    "usr/local/bin",
    "usr/local/go/bin",
];

/// Commands of Bazel that may get modules, or that show that it is used.
const BAZEL_COMMANDS: [&str; 12] = [
    "aquery", "build", "coverage", "cquery", "fetch", "info", "mod", "query", "run", "sync",
    "test", "vendor",
];

/// Where Go itself comes from.
const DOWNLOADS: [&str; 6] = [
    "dl.google.com/go",
    "go.dev/dl",
    "golang.org/dl",
    "golang.org/toolchain",
    "storage.googleapis.com/golang",
    "go.dev/toolchain",
];

/// With these, Go downloads no module and no toolchain, and asks no checksum
/// database. With only the first, it still asks that about a module that it has
/// but that `go.sum` lacks, and without `GONOPROXY` it goes to the host of a
/// module that the `go.env` of its own installation has in `GOPRIVATE` or
/// `GONOPROXY`, as runs of Go 1.25.14 and 1.27.5 show. They say nothing about
/// what the user keeps private.
const NO_DOWNLOADS: [(&str, &str); 3] = [
    ("GOPROXY", "off"),
    ("GONOPROXY", "none"),
    ("GOSUMDB", "off"),
];

/// What jdix knows about a builder with network access before it starts.
#[derive(Debug)]
pub(crate) struct GoBuilder {
    /// The derivation, for a message.
    drv: String,
    /// Why it may run Go, as far as its derivation tells.
    evidence: Option<String>,
    /// The base names of its plain sources.
    sources: BTreeSet<String>,
    /// It gets the `GOPROXY` of the host, and nothing in the derivation seems
    /// to change it.
    gets_proxy: bool,
}

impl GoBuilder {
    /// `path` names the derivation. None for a builder without network access.
    pub(super) fn new(path: &str, drv: &Derivation) -> Option<Self> {
        drv.pin.as_ref()?;
        let mut words = Words::default();
        words.name("its name", &drv.name);
        for input in drv.inputs.drvs.keys() {
            words.store_name(input.strip_suffix(".drv").unwrap_or(input));
        }
        for input in &drv.inputs.srcs {
            words.store_name(input);
        }
        words.text(&drv.builder);
        drv.args.iter().for_each(|arg| words.text(arg));
        for (key, value) in &drv.env {
            words.entry(key, &Value::String(value.clone()));
        }
        for (key, value) in drv.structured_attrs.iter().flatten() {
            words.entry(key, value);
        }
        Some(Self {
            drv: path.to_owned(),
            evidence: words.evidence,
            sources: drv.inputs.srcs.iter().cloned().collect(),
            gets_proxy: drv.impure_variables().contains(&"GOPROXY") && !words.sets_proxy,
        })
    }

    /// Fail if the builder may ask for Go modules whose names the user's Go
    /// settings, read with `var`, keep from the servers that it would ask.
    pub(crate) fn check(&self, var: impl Fn(&str) -> Option<OsString>) -> Result<(), BuildError> {
        match &self.evidence {
            Some(evidence) => self.check_settings(evidence, var),
            None => Ok(()),
        }
    }

    /// Like [Self::check], now that everything the builder sees is there.
    /// `closure` has that by base name. A project can keep `bin/go` in Git
    /// without using it in this builder, so programs in a plain source don't
    /// count. [Self::variables] are for those.
    pub(super) fn check_inputs(
        &self,
        closure: &BTreeMap<String, LocalObject>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<(), BuildError> {
        if self.evidence.is_some() {
            return self.check(var);
        }
        let with_go = closure.iter().find(|(base, _)| {
            base.get(33..).is_some_and(is_go)
                || !self.sources.contains(*base)
                    && PROGRAMS
                        .iter()
                        .any(|dir| has_go(&format!("{STORE}{base}/{dir}"), closure))
        });
        match with_go {
            Some((_, object)) => {
                self.check_settings(&format!("{} is among its inputs", object.store_path), var)
            }
            None => Ok(()),
        }
    }

    /// Variables for a builder that passed [Self::check_inputs]. If any name is
    /// private, a Go in it that nothing gave away is to fail rather than to send
    /// one. They are no part of the recipe, as the output has to match its hash
    /// whatever they say.
    pub(super) fn variables(
        &self,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> &'static [(&'static str, &'static str)] {
        match GoSettings::builder_refusals(var, self.gets_proxy) {
            Ok(refusals) if refusals.is_empty() => &[],
            _ => &NO_DOWNLOADS,
        }
    }

    fn check_settings(
        &self,
        evidence: &str,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<(), BuildError> {
        let refuse = |reason: &str, advice: &str| {
            BuildError::Unsupported(format!(
                "{}: its own builder would run with network access and may get Go modules \
                 ({evidence}). jdix does not start it, because {reason}. Which modules it asks for \
                 is unknown, so no approval or go-proxy grant covers it. {advice}",
                self.drv
            ))
        };
        let refusals = GoSettings::builder_refusals(var, self.gets_proxy).map_err(|error| {
            refuse(
                &format!("your Go settings can't be read: {error}"),
                "Fix them first",
            )
        })?;
        if refusals.is_empty() {
            return Ok(());
        }
        let reasons: Vec<_> = refusals.iter().map(|(reason, _)| reason.as_str()).collect();
        let settings: Vec<_> = refusals.iter().map(|(_, setting)| *setting).collect();
        Err(refuse(
            &reasons.join(", and "),
            &format!(
                "Vendor the modules instead (for buildGoModule: run go mod vendor, add the vendor \
                 directory to Git and set vendorHash = null), or get the output from a binary \
                 cache. If proxy.golang.org and sum.golang.org may learn the names of all modules \
                 of this build, set {} for this run",
                settings.join(" ")
            ),
        ))
    }
}

/// What the texts of a derivation say about Go.
#[derive(Default)]
struct Words {
    evidence: Option<String>,
    /// `GOPROXY` is mentioned other than as a variable to pass on.
    sets_proxy: bool,
}

impl Words {
    fn found(&mut self, evidence: impl FnOnce() -> String) {
        self.evidence.get_or_insert_with(evidence);
    }

    fn name(&mut self, what: &str, name: &str) {
        if is_go(name) {
            self.found(|| format!("{what} is {name}"));
        }
    }

    /// The name of a store object, after its hash.
    fn store_name(&mut self, base: &str) {
        self.name("one of its inputs", base.get(33..).unwrap_or_default());
    }

    fn entry(&mut self, key: &str, value: &Value) {
        if key == "impureEnvVars" {
            // Passing on GOPROXY does not change it.
            let mut names = Self::default();
            names.value(value);
            if let Some(evidence) = names.evidence {
                self.found(|| evidence);
            }
            return;
        }
        self.text(key);
        self.value(value);
    }

    fn value(&mut self, value: &Value) {
        match value {
            Value::String(text) => match serde_json::from_str(text) {
                // Attributes as JSON, where `\n` would hide the start of a word.
                Ok(nested @ (Value::Object(_) | Value::Array(_))) => self.value(&nested),
                _ => self.text(text),
            },
            Value::Array(values) => values.iter().for_each(|value| self.value(value)),
            Value::Object(entries) => {
                for (key, value) in entries {
                    self.entry(key, value);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn text(&mut self, text: &str) {
        let other = |char: char| !char.is_ascii_alphanumeric() && char != '_';
        let words: BTreeSet<_> = text.split(other).collect();
        self.sets_proxy |= words.contains("GOPROXY");
        if let Some(name) = VARIABLES.iter().find(|name| words.contains(*name)) {
            self.found(|| format!("it uses {name}"));
        }
        for (at, _) in text.match_indices(STORE) {
            let path = &text[at + STORE.len()..];
            let end = path.find(|char: char| !char.is_ascii() || !super::name_byte(char as u8));
            self.store_name(&path[..end.unwrap_or(path.len())]);
        }
        if let Some(address) = DOWNLOADS.iter().find(|address| text.contains(*address)) {
            self.found(|| format!("it mentions {address}"));
        }
        let apart = |char: char| char.is_whitespace() || "\"'`$(){}[];&|<>=,\\".contains(char);
        let mut parts = text.split(apart).filter(|part| !part.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let (dir, program) = part.rsplit_once('/').unwrap_or(("", part));
            if !is_program(program) {
                // An archive of Go, or its programs in PATH.
                let archive = is_version(program.strip_prefix("go").unwrap_or_default())
                    && [".linux-", ".darwin-"]
                        .iter()
                        .any(|os| program.contains(os));
                let path = part.starts_with("go/bin") || part.contains("/go/bin");
                if archive || path {
                    self.found(|| format!("it mentions {part}"));
                }
                continue;
            }
            // Both names are also words in a comment.
            let commands: &[&str] = match program.starts_with("bazel") {
                true => &BAZEL_COMMANDS,
                false => &COMMANDS,
            };
            let used = dir == "bin"
                || dir.ends_with("/bin")
                || parts.peek().is_some_and(|next| {
                    next.starts_with('-') && next.len() > 1 || commands.contains(next)
                })
                || {
                    let start = part.as_ptr() as usize - text.as_ptr() as usize;
                    takes_variable(&text[start + part.len()..])
                };
            if used {
                self.found(|| format!("it runs {program}"));
            }
        }
    }
}

/// Whether the first argument in `rest`, which follows the name of a program,
/// begins with something that is only known when it runs: `$x`, `${x}`, `$(x)`,
/// `"$@"` or `@x@`.
fn takes_variable(rest: &str) -> bool {
    let after = rest.strip_prefix(['"', '\'']).unwrap_or(rest);
    let blank = |char: char| matches!(char, ' ' | '\t');
    let mut argument = after.trim_start_matches(blank);
    while let Some(next) = argument.strip_prefix("\\\n") {
        argument = next.trim_start_matches(blank);
    }
    if argument.len() == after.len() {
        return false;
    }
    let argument = argument.strip_prefix('"').unwrap_or(argument);
    let name = |char: char| char.is_ascii_alphanumeric() || char == '_';
    if let Some(rest) = argument.strip_prefix('$') {
        return rest.starts_with(|char| name(char) || matches!(char, '{' | '(' | '@' | '*'));
    }
    argument
        .strip_prefix('@')
        .and_then(|rest| rest.split_once('@'))
        .is_some_and(|(inner, _)| !inner.is_empty() && inner.chars().all(name))
}

fn is_version(text: &str) -> bool {
    text.starts_with(|char: char| char.is_ascii_digit())
}

/// Whether a program of this name is Go, such as `go1.25`, or gets one: Bazel
/// downloads Go and modules for its Go rules.
fn is_program(name: &str) -> bool {
    let version = |rest: &str| {
        rest.is_empty()
            || rest
                .trim_start_matches(['-', '_'])
                .split('.')
                .all(is_version)
    };
    let known = |program: &str| name.strip_prefix(program).is_some_and(version);
    ["go", "bazel", "bazelisk"].into_iter().any(known)
}

/// Whether the directory `dir` of the store has such a program. Links on the way
/// lead where they do in the sandbox, to objects of `closure` in the private
/// store. One that leaves the store leads nowhere, never to a directory of this
/// machine. The program itself can be any link.
fn has_go(dir: &str, closure: &BTreeMap<String, LocalObject>) -> bool {
    let Ok(dir) = resolve(dir, closure) else {
        return false;
    };
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.file_name())
        .any(|name| name.to_str().is_some_and(is_program))
}

/// Whether a package of this name has a Go toolchain or Go modules: `go-1.25.4`,
/// `golang-1.25`, `gomod2nix`, `NAME-go-modules`. Bazel counts too. Not
/// `cargo-modules`, or `go-ethereum-1.2`, which may be the source of something
/// else.
fn is_go(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let modules = name.match_indices("go").any(|(at, _)| {
        let rest = name[at + 2..].trim_start_matches(['-', '_']);
        !name[..at].ends_with(|char: char| char.is_ascii_alphanumeric()) && rest.starts_with("mod")
    });
    if let Some(rest) = name.strip_prefix("bazel") {
        return !rest.starts_with(|char: char| char.is_ascii_alphabetic())
            || rest.starts_with("isk");
    }
    let Some(rest) = name.strip_prefix("go") else {
        return modules;
    };
    let rest = rest.strip_prefix("lang").unwrap_or(rest);
    let version = rest.trim_start_matches(['-', '_', '.']);
    let kinds = [
        "bin",
        "bootstrap",
        "darwin",
        "linux",
        "sdk",
        "tip",
        "toolchain",
        "unstable",
        "unwrapped",
        "wrapped",
        "wrapper",
    ];
    modules
        || version.is_empty()
        || is_version(version)
        || kinds.contains(&version.split(['-', '_', '.']).next().unwrap_or_default())
}

#[cfg(all(test, unix))]
mod tests;
