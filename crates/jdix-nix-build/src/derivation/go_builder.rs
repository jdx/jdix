//! Fixed-output builders with network access that may get Go modules.
//!
//! jdix checks the modules that it gets itself against the user's Go settings.
//! What another builder asks for is unknown, and it sees none of `GOPRIVATE`
//! and the like. So it does not start if these settings keep any name private.
//! It is better to take one builder too many for one that has Go than to miss
//! one: the first only fails with an error.
use super::{Derivation, STORE};
use crate::{BuildError, GoSettings, LocalObject};
use serde_json::Value;
use std::collections::BTreeSet;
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

/// Where a Go installation has its program, below a store object.
const PROGRAMS: [&str; 4] = ["bin/go", "go/bin/go", "share/go/bin/go", "libexec/bin/go"];

/// What jdix knows about a builder with network access before it starts.
#[derive(Debug)]
pub(crate) struct GoBuilder {
    /// The derivation, for a message.
    drv: String,
    /// Why it may run Go, as far as its derivation tells.
    evidence: Option<String>,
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
    pub(super) fn check_inputs<'a>(
        &self,
        objects: impl IntoIterator<Item = &'a LocalObject>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Result<(), BuildError> {
        if self.evidence.is_some() {
            return self.check(var);
        }
        let with_go = objects.into_iter().find(|object| {
            let base = object.store_path.strip_prefix(STORE);
            base.and_then(|base| base.get(33..)).is_some_and(is_go)
                || PROGRAMS
                    .iter()
                    // A link may only resolve inside the sandbox.
                    .any(|program| object.path.join(program).symlink_metadata().is_ok())
        });
        match with_go {
            Some(object) => {
                self.check_settings(&format!("{} is among its inputs", object.store_path), var)
            }
            None => Ok(()),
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
        let apart = |char: char| char.is_whitespace() || "\"'`$(){}[];&|<>=,\\".contains(char);
        let mut parts = text.split(apart).filter(|part| !part.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let command = part == "go" || part.ends_with("/go");
            if part.ends_with("bin/go")
                || command
                    && parts
                        .peek()
                        .is_some_and(|next| next.starts_with('-') || COMMANDS.contains(next))
            {
                self.found(|| "it runs go".into());
            }
        }
    }
}

/// Whether a package of this name has a Go toolchain or Go modules: `go-1.25.4`,
/// `golang-1.25`, `gomod2nix`, `NAME-go-modules`. Not `cargo-modules`, or
/// `go-ethereum-1.2`, which may be the source of something else.
fn is_go(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let modules = name.match_indices("go").any(|(at, _)| {
        let rest = name[at + 2..].trim_start_matches(['-', '_']);
        !name[..at].ends_with(|char: char| char.is_ascii_alphanumeric()) && rest.starts_with("mod")
    });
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
        || version.starts_with(|char: char| char.is_ascii_digit())
        || kinds.contains(&version.split(['-', '_', '.']).next().unwrap_or_default())
}

#[cfg(all(test, unix))]
mod tests;
