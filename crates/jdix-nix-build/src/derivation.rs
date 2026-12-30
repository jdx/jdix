use crate::{BuildError, BuildPlan, Input, StagedInput};
use BuildError::{Invalid, Unsupported};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod develop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[doc(hidden)]
pub use develop::DEV_SHELL_SANDBOX_ONLY;
#[cfg(target_os = "linux")]
pub use develop::DevShellLibraries;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use develop::is_after_setup_started;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use develop::{
    DataVariables, DevEnvironment, DevShellEnv, DevShellLaunch, DevShellOutput, DevShellPlan,
    DevShellProgram, HookExports, ShellVariable,
};

mod channel;
mod fixed;
mod go_builder;
mod graph;
mod native;
mod output_checks;
mod proxy;
mod references;
mod relocated;
pub(crate) mod store;
mod structured;

pub(crate) use channel::Channel;
pub(crate) use fixed::downloadable;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use fixed::{
    Download, FixedSource, InlineMirrors, Known, MAX_MIRRORS, Pin, Recorded, Refusal, Unverified,
    check_signed, fetch_input, matches_pin, read_list, supplied_nar_hash, write_text_mirrors,
};
pub use fixed::{Fetcher, PublicGoProxy};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fixed::{GoProxyInput, GoProxyLimits, GoProxyRequest};
pub use graph::{BuildCache, BuildGraph, MaxJobs};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use native::AppProgram;
pub use native::{LockedFlake, LockedFlakeBundle, StagedBuilder};
use output_checks::OutputChecks;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use references::decode_nix32;
pub use relocated::{RelocatedBuildCache, RelocatedBuildGraph};
#[cfg(target_os = "macos")]
pub use store::stop_builds;
pub use store::{LocalObject, StoreInputs, StoreOutput, StoreOutputs, StorePlan};

pub(crate) const STORE: &str = "/nix/store/";

/// Attributes that start with `__` but that Nix gives no meaning and passes on
/// like any other. Nix's special attributes start the same way, so every other
/// such name stays refused. Each was checked with a Nix 2.36 probe.
const PLAIN_ATTRS: [&str; 6] = [
    // TeX Live's `build-tex-env.sh` in nixpkgs reads these two.
    "__combine",
    "__formatsOf",
    // The EGL loader of libglvnd reads this one.
    "__EGL_VENDOR_LIBRARY_DIRS",
    // Misspelled in nixpkgs 26.05, so they set nothing: gnome-2048, ray and
    // aioopenssl.
    "__structuredArgs",
    "__structuredAttres",
    "__darwinAlowLocalNetworking",
];

/// Crane's setup hook exports `NAME` for each variable `__CRANE_EXPORT_NAME`,
/// which it sets when cross-compiling. The names contain the target platform.
const CRANE_PREFIX: &str = "__CRANE_EXPORT_";

/// The host variables that every builder of a fixed output gets, whether its
/// derivation lists them in `impureEnvVars` or not. Without them it would go
/// around the user's proxy, or fail where that is the only way out. The output
/// has to match its hash whatever they say.
const PROXY_VARIABLES: [&str; 10] = [
    "http_proxy",
    "https_proxy",
    "ftp_proxy",
    "all_proxy",
    "no_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "FTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

/// The other host variable such a builder may read, if its derivation lists it.
/// Any derivation can list any name, and these builders have network access, so
/// a token in the environment of whoever runs jdix must not reach one.
const GOPROXY: &str = "GOPROXY";

/// The `value` of the host for a variable that a fixed-output builder is about
/// to get, see [Derivation::impure_variables]. One that has or may have a secret
/// is refused rather than left out: without its `GOPROXY`, Go would ask the
/// public proxy for private modules, and without the others a builder would go
/// around the user's proxy.
fn check_impure_value(name: &str, value: &str) -> Result<(), BuildError> {
    let refuse = |what: &str, instead: &str| {
        Err(Unsupported(format!(
            "a fixed-output builder gets {name}, which has {what} here. The builder has \
             network access and could send it anywhere. Unset {name}, or use a proxy {instead}"
        )))
    };
    // User and password come before an `@`, which these have no other use for.
    if value.contains('@') {
        return refuse("a user name or password", "that needs no password");
    }
    let more = match name {
        // Hosts and networks, such as `10.0.0.0/8`, and no URL.
        "no_proxy" | "NO_PROXY" => false,
        "GOPROXY" => value.split([',', '|']).any(more_than_a_host),
        _ => more_than_a_host(value),
    };
    if more {
        return refuse(
            "a URL with a path, a query or a fragment, which can be a token",
            "whose URL is only a host and a port",
        );
    }
    Ok(())
}

/// Whether anything but `/` follows the host and port of `url`, which may lack
/// its scheme.
fn more_than_a_host(url: &str) -> bool {
    let url = url.trim();
    let rest = match url.split_once("://") {
        Some((scheme, rest)) if !scheme.contains(['/', '\\', '?', '#']) => rest,
        _ => url,
    };
    rest.find(['/', '\\', '?', '#'])
        .is_some_and(|at| &rest[at..] != "/")
}

/// Whether `key` starts with `__` but is known to be an ordinary attribute.
fn plain_attr(key: &str) -> bool {
    PLAIN_ATTRS.contains(&key) || key.starts_with(CRANE_PREFIX)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    derivations: BTreeMap<String, Derivation>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Derivation {
    version: u32,
    name: String,
    system: String,
    builder: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    inputs: Inputs,
    outputs: BTreeMap<String, Output>,
    /// Present for `__structuredAttrs = true`. Only builds that see original
    /// store paths support it.
    #[serde(
        default,
        rename = "structuredAttrs",
        skip_serializing_if = "Option::is_none"
    )]
    structured_attrs: Option<serde_json::Map<String, serde_json::Value>>,
    /// The hash of a fixed output whose builder runs, see
    /// [Derivation::parse_fixed]. Never part of the document itself.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pin: Option<Pin>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    srcs: Vec<String>,
    drvs: BTreeMap<String, Dependency>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Dependency {
    outputs: Vec<String>,
    dynamic_outputs: BTreeMap<String, serde_json::Value>,
}

// Fixed-output and content-addressed outputs carry extra fields or no path.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Output {
    path: String,
}

fn name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"+-._?=".contains(&c)
}

pub(crate) fn check_name(name: &str) -> Result<(), BuildError> {
    let bytes = name.as_bytes();
    if bytes.len() < 34
        || !bytes[..32]
            .iter()
            .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(b))
        || bytes[32] != b'-'
        || !bytes[33..].iter().copied().all(name_byte)
    {
        return Err(Invalid(format!("bad store name {name}")));
    }
    Ok(())
}

pub(crate) fn host_system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

/// The 32-bit system an x86_64-linux machine also builds for, as Nix does by
/// default (see `extra-platforms` in its manual).
pub(crate) const LINUX32: &str = "i686-linux";

/// Whether a machine of system `host` runs builders for `system` itself.
fn builds_on(host: &str, system: &str) -> bool {
    system == host || (host == "x86_64-linux" && system == LINUX32)
}

impl Derivation {
    /// Parse one derivation, naming content-addressed and other outputs
    /// without a store path instead of failing on their extra fields.
    fn parse(name: &str, json: &str) -> Result<Self, BuildError> {
        serde_json::from_str(json).map_err(|error| {
            let value: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
            let outputs = value.get("outputs").and_then(|o| o.as_object());
            match outputs.and_then(|o| o.iter().find(|(_, o)| o.get("path").is_none())) {
                Some((output, _)) => {
                    Unsupported(format!("content-addressed output {output} of {name}"))
                }
                None => error.into(),
            }
        })
    }

    /// Parse a fixed-output derivation whose own builder will run. Its output
    /// path follows from the name and hash, and [Self::pin] keeps the hash the
    /// result must have.
    fn parse_fixed(name: &str, json: &str) -> Result<Self, BuildError> {
        let (pin, out) = Pin::parse(name, json)?;
        let mut value: serde_json::Value = serde_json::from_str(json)?;
        value["outputs"] = serde_json::json!({ "out": { "path": out } });
        let mut drv: Self = serde_json::from_value(value)?;
        drv.pin = Some(pin);
        Ok(drv)
    }

    /// The variables of the host that the builder of a fixed output gets. Any
    /// other builder gets none, and `impureEnvVars` is a variable like any other
    /// there, as in Nix 2.36. For a fixed output these are all
    /// [PROXY_VARIABLES], and [GOPROXY] if the derivation lists it. One that the
    /// derivation sets itself, in upper or lower case, keeps its value unless
    /// it is listed.
    fn impure_variables(&self) -> Vec<&str> {
        let listed: Vec<&str> = match (&self.pin, &self.structured_attrs) {
            (None, _) => return Vec::new(),
            (_, Some(attrs)) => attrs
                .get("impureEnvVars")
                .and_then(|names| names.as_array())
                .map(|names| names.iter().filter_map(|name| name.as_str()).collect())
                .unwrap_or_default(),
            (_, None) => self
                .env
                .get("impureEnvVars")
                .map(|names| names.split_whitespace().collect())
                .unwrap_or_default(),
        };
        let attrs = self.structured_attrs.as_ref();
        let nested = attrs.and_then(|attrs| attrs.get("env")?.as_object());
        let own = |name: &str| {
            [name.to_ascii_lowercase(), name.to_ascii_uppercase()]
                .iter()
                .any(|name| {
                    self.env.contains_key(name)
                        || [attrs, nested]
                            .iter()
                            .flatten()
                            .any(|attrs| attrs.contains_key(name))
                })
        };
        let proxies = PROXY_VARIABLES.into_iter();
        let mut names: Vec<_> = proxies
            .filter(|name| listed.contains(name) || !own(name))
            .collect();
        names.extend(listed.contains(&GOPROXY).then_some(GOPROXY));
        names
    }

    /// Fail if this builder would go around the proxy of the user, would get a
    /// value of the host that it may not have, see [check_impure_value], or
    /// would use a proxy on this machine, which it can't reach. `var` reads a
    /// variable of the host.
    fn check_impure_values(
        &self,
        var: impl Fn(&str) -> Option<String>,
        lookup: proxy::Lookup,
    ) -> Result<(), BuildError> {
        // First, as another proxy would not help it.
        if let Some(builder) = proxy::Downloader::new(self) {
            builder.check(&var)?;
        }
        let names = self.impure_variables().into_iter();
        let set: Vec<_> = names.filter_map(|name| Some((name, var(name)?))).collect();
        for (name, value) in &set {
            check_impure_value(name, value)?;
        }
        proxy::check(&self.name, &set, lookup)
    }

    fn validate(&self, name: &str) -> Result<(), BuildError> {
        self.validate_build(name, Purpose::Build)
    }

    fn validate_store_build(&self, name: &str) -> Result<(), BuildError> {
        self.validate_build(name, Purpose::StoreBuild)?;
        store::check_names(self, true)
    }

    /// A development shell's root, whose environment a command runs in but
    /// whose outputs are never built.
    fn validate_dev_root(&self, name: &str) -> Result<(), BuildError> {
        self.validate_build(name, Purpose::DevRoot)?;
        store::check_names(self, false)
    }

    /// The checks each output must pass, by output name. `outputs` maps every
    /// output to its store base name. An output without checks may be absent.
    fn output_checks(
        &self,
        outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, OutputChecks>, BuildError> {
        match &self.structured_attrs {
            Some(attrs) => OutputChecks::parse(attrs, outputs),
            None => OutputChecks::parse_legacy(&self.env, outputs),
        }
    }

    fn validate_build(&self, name: &str, purpose: Purpose) -> Result<(), BuildError> {
        check_name(name)?;
        if !name.ends_with(".drv") || self.version != 4 {
            return Err(Unsupported("expected v4 .drv".into()));
        }
        // Checks what it reads.
        let channel = match purpose {
            Purpose::StoreBuild => Channel::new(self)?,
            _ => None,
        };
        let valid_builder = if self.builder.starts_with(STORE) {
            !Path::new(&self.builder)
                .components()
                .any(|part| part == Component::ParentDir)
        } else {
            channel.is_some() || (self.builder == "/bin/sh" && purpose == Purpose::StoreBuild)
        };
        if !valid_builder {
            return Err(Unsupported(format!("builder {}", self.builder)));
        }
        // A relocated build and a shell run with the host's own personality,
        // so they are only for the host's system.
        let host = host_system();
        let buildable = match purpose {
            Purpose::Build => self.system == host,
            Purpose::StoreBuild => channel.is_some() || builds_on(&host, &self.system),
            Purpose::DevRoot if self.system != host => {
                return Err(Unsupported(format!(
                    "development shell for system {} on {host}",
                    self.system
                )));
            }
            Purpose::DevRoot => true,
        };
        if !buildable || !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(format!("system {}", self.system)));
        }
        let outputs = self.output_paths()?;
        if let Some(attrs) = &self.structured_attrs {
            let fields = [
                ("builder", self.builder.as_str()),
                ("name", self.name.as_str()),
                ("system", self.system.as_str()),
            ];
            return structured::validate(
                attrs,
                &self.env,
                fields,
                &outputs,
                structured::Checks {
                    outputs: purpose != Purpose::DevRoot,
                    fixed: self.pin.is_some(),
                },
            );
        }
        // Without an `outputs` attribute, Nix declares only `out`. With one,
        // the variable lists every output once, the first being the default.
        let declared: Vec<&str> = match self.env.get("outputs") {
            Some(names) => names.split(' ').collect(),
            None => vec!["out"],
        };
        let unique: BTreeSet<&str> = declared.iter().copied().collect();
        if unique.len() != declared.len() || !unique.iter().eq(outputs.keys()) {
            return Err(Invalid(
                "outputs does not match the declared outputs".into(),
            ));
        }
        for (key, value) in &self.env {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(Invalid(format!("bad environment key {key:?}")));
            }
            match key.as_str() {
                "builder" if value == &self.builder => (),
                "system" if value == &self.system => (),
                "name" if value == &self.name => (),
                // Checked above, as are the output paths below.
                "outputs" => (),
                key if outputs.contains_key(key) => (),
                "builder" | "system" | "name" => return Err(Invalid(key.clone())),
                // Nix's builder honors these only as "1". nixpkgs writes
                // __noChroot = isDarwin, which is "" elsewhere.
                "__darwinAllowLocalNetworking"
                | "__noChroot"
                | "__structuredAttrs"
                | "__sandboxProfile"
                | "__propagatedSandboxProfile"
                | "__propagatedImpureHostDeps"
                | "disallowedReferences"
                | "disallowedRequisites"
                    if value.is_empty() => {}
                // As in Nix, a derivation's HOME replaces /homeless-shelter for
                // its builder. The sandbox grants nothing for it. Development
                // shells ignore it and always run stdenv/setup with
                // HOME=/homeless-shelter, and a build with relocated inputs
                // sets its own.
                "HOME" if purpose != Purpose::Build => {}
                "requiredSystemFeatures" => {
                    check_system_features(
                        value
                            .split([' ', '\t', '\n', '\r'])
                            .filter(|feature| !feature.is_empty()),
                    )?;
                }
                // Ordinary Darwin stdenv declares these system files even for
                // a pure build. No additional host paths or profiles.
                "__impureHostDeps"
                    if self.system.ends_with("-darwin")
                        && value.split_whitespace().all(darwin_host_dep) => {}
                // nixpkgs' Python packages ask for the system configuration
                // service on Darwin. Store-path builds, which audit the
                // legacy lists too, grant that one rule.
                "__sandboxProfile"
                    if purpose == Purpose::StoreBuild
                        && self.system.ends_with("-darwin")
                        && configd_profile(value) => {}
                references::ATTRIBUTE if value.is_empty() || purpose != Purpose::Build => {
                    references::parse(value)?;
                }
                // Store-path builds parse these below and check the outputs.
                // A development shell's root has no outputs to check.
                "allowedReferences"
                | "allowedRequisites"
                | "disallowedReferences"
                | "disallowedRequisites"
                    if purpose != Purpose::Build => {}
                // Checked against the output when it was parsed.
                "outputHash" | "outputHashMode" | "outputHashAlgo" if self.pin.is_some() => {}
                references::ATTRIBUTE
                | "allowedReferences"
                | "allowedRequisites"
                | "disallowedReferences"
                | "disallowedRequisites"
                | "outputChecks"
                | "unsafeDiscardReferences"
                | "outputHash"
                | "outputHashMode"
                | "outputHashAlgo" => return Err(Unsupported(key.clone())),
                "PATH"
                | "HOME"
                | "NIX_STORE"
                | "NIX_BUILD_TOP"
                | "NIX_BUILD_CORES"
                | "NIX_ATTRS_JSON_FILE"
                | "NIX_ATTRS_SH_FILE"
                | "PWD" => return Err(Unsupported(key.clone())),
                // As in Nix, the value is ignored: builds and shells set these to
                // their own directory after the derivation's variables.
                "TMPDIR" | "TMP" | "TEMP" | "TEMPDIR" => (),
                key if plain_attr(key) => (),
                _ if key.starts_with("__") => return Err(Unsupported(key.clone())),
                _ => (),
            }
        }
        for (name, path) in &outputs {
            if self.env.get(*name).and_then(|p| p.strip_prefix(STORE)) != Some(path) {
                return Err(Invalid(format!("{name} does not match its output path")));
            }
        }
        if purpose == Purpose::StoreBuild {
            // Fail before building anything if a check is malformed.
            self.output_checks(&outputs)?;
        }
        Ok(())
    }

    /// The names in `passAsFile`, as written. With structured attributes it is
    /// an attribute like any other and lists nothing.
    fn pass_as_file(&self) -> BTreeSet<&str> {
        let list = match &self.structured_attrs {
            Some(_) => "",
            None => self.env.get("passAsFile").map_or("", String::as_str),
        };
        // Any other blank, such as a form feed, belongs to a name.
        list.split([' ', '\t', '\n', '\r'])
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Output names and store base names of an input-addressed derivation.
    /// Fixed and content-addressed outputs carry other fields and fail to
    /// parse earlier. Each path is named like Nix's: the derivation name,
    /// with `-<output>` for any output but `out`.
    fn output_paths(&self) -> Result<BTreeMap<&str, &str>, BuildError> {
        if self.outputs.is_empty() {
            return Err(Unsupported("expected at least one output".into()));
        }
        let mut paths = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (name, output) in &self.outputs {
            if !output_name(name) {
                return Err(Unsupported(format!("output name {name:?}")));
            }
            check_name(&output.path)?;
            let suffix = match name.as_str() {
                "out" => self.name.clone(),
                _ => format!("{}-{name}", self.name),
            };
            if output.path[33..] != suffix || !seen.insert(&output.path[..32]) {
                return Err(Invalid(format!("unexpected path for output {name}")));
            }
            paths.insert(name.as_str(), output.path.as_str());
        }
        Ok(paths)
    }

    /// The store base name of the single output `out`, for builders that
    /// support no other.
    fn single_out(&self) -> Result<&str, BuildError> {
        self.outputs
            .get("out")
            .filter(|_| self.outputs.len() == 1)
            .map(|out| out.path.as_str())
            .ok_or_else(|| Unsupported("expected one output named out".into()))
    }

    /// Relocated builds do not stage attribute files, and build only the
    /// single output `out`.
    fn validate_without_build_files(&self, name: &str) -> Result<&str, BuildError> {
        self.validate(name)?;
        self.without_build_files()
    }

    /// The single output `out`, for a derivation whose attribute files are
    /// never staged: relocated builds and macOS development commands.
    fn without_build_files(&self) -> Result<&str, BuildError> {
        let out = self.single_out()?;
        if self.env.get("passAsFile").is_some_and(|v| !v.is_empty()) {
            return Err(Unsupported("passAsFile".into()));
        }
        if self
            .env
            .get(references::ATTRIBUTE)
            .is_some_and(|v| !v.is_empty())
        {
            return Err(Unsupported(references::ATTRIBUTE.into()));
        }
        if self.structured_attrs.is_some() {
            return Err(Unsupported(
                "structured attributes need original store paths; use BuildGraph".into(),
            ));
        }
        Ok(out)
    }
}

/// The system features official Nix 2.36 grants by default on x86_64-linux,
/// aarch64-linux and aarch64-darwin alike. They only choose a builder and ask
/// nothing of the sandbox. Linux Nix also lists `uid-range`, and `kvm` where
/// the device exists, but this sandbox provides neither.
const SYSTEM_FEATURES: [&str; 3] = ["benchmark", "big-parallel", "nixos-test"];

/// Refuse a derivation that requires any other feature, as Nix does when the
/// machine lacks it.
fn check_system_features<'a>(
    required: impl IntoIterator<Item = &'a str>,
) -> Result<(), BuildError> {
    for feature in required {
        if !SYSTEM_FEATURES.contains(&feature) {
            return Err(Unsupported(format!("requiredSystemFeatures {feature:?}")));
        }
    }
    Ok(())
}

/// An output name Nix accepts that cannot also name a variable the build
/// sets itself or a special derivation attribute.
fn output_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(name_byte)
        && !name.starts_with("__")
        && !matches!(
            name,
            "." | ".."
                | "drvPath"
                | "builder"
                | "system"
                | "name"
                | "outputs"
                | "args"
                | "PATH"
                | "HOME"
                | "NIX_STORE"
                | "NIX_BUILD_TOP"
                | "NIX_BUILD_CORES"
                | "NIX_ATTRS_JSON_FILE"
                | "NIX_ATTRS_SH_FILE"
                | "NIX_LOG_FD"
                | "PWD"
                | "TERM"
                | "TMPDIR"
                | "TMP"
                | "TEMP"
                | "TEMPDIR"
        )
}

impl Inputs {
    fn required(&self) -> Result<BTreeSet<Input>, BuildError> {
        let mut required = BTreeSet::new();
        for src in &self.srcs {
            check_name(src)?;
            if !required.insert(Input::Source(src.clone())) {
                return Err(Invalid(format!("duplicate input {src}")));
            }
        }
        for (drv, dep) in &self.drvs {
            check_name(drv)?;
            if !drv.ends_with(".drv") || dep.outputs.is_empty() {
                return Err(Unsupported(format!("input derivation {drv}")));
            }
            if !dep.dynamic_outputs.is_empty() {
                return Err(Unsupported(format!("dynamic outputs of {drv}")));
            }
            for output in &dep.outputs {
                if output.is_empty()
                    || !required.insert(Input::Output {
                        drv: drv.clone(),
                        output: output.clone(),
                    })
                {
                    return Err(Invalid(format!("invalid input {drv}:{output}")));
                }
            }
        }
        Ok(required)
    }
}

/// The characters a private path may hold, the same set relocation accepts
/// for a prefix: letters and numbers in any script, common combining
/// accents, and `/._+-`. None of them is special in shell text.
fn safe_path_chars(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_alphanumeric()
            || matches!(
                c,
                '/' | '.' | '_' | '-' | '+' | '\u{0300}'..='\u{036f}' | '\u{3099}' | '\u{309a}'
            )
    })
}

fn physical(path: &Path) -> Result<&str, BuildError> {
    let text = path
        .to_str()
        .ok_or_else(|| Invalid("non-UTF-8 prefix".into()))?;
    let Some((parent, name)) = path.parent().zip(path.file_name()) else {
        return Err(Invalid(format!("expected a private object path: {text}")));
    };
    // The object itself may be a symlink within the verified closure.
    if !path.is_absolute()
        || path.starts_with("/nix")
        || parent.canonicalize()?.join(name).as_os_str() != path.as_os_str()
        || !safe_path_chars(text)
    {
        return Err(Invalid(format!(
            "expected a canonical private path: {text}"
        )));
    }
    Ok(text)
}

// Consume a complete store name, never a substring of a longer one. Do not
// reinterpret a replacement as another reference.
fn rewrite(mut value: &str, paths: &BTreeMap<&str, &str>) -> Result<String, BuildError> {
    if value.contains('\0') {
        return Err(Invalid("NUL in argument or environment".into()));
    }
    let mut result = String::new();
    while let Some((before, rest)) = value.split_once(STORE) {
        result.push_str(before);
        let len = rest.bytes().take_while(|&c| name_byte(c)).count();
        let (name, after) = rest.split_at(len);
        let mapped = paths
            .get(name)
            .ok_or_else(|| Invalid(format!("unbound {STORE}{name}")))?;
        result.push_str(mapped);
        value = after;
    }
    result.push_str(value);
    Ok(result)
}

/// An argument or variable as a relocated builder sees it: the placeholder of
/// `out` resolved, and every store path mapped.
fn relocate(value: &str, out: &str, paths: &BTreeMap<&str, &str>) -> Result<String, BuildError> {
    let logical = value.replace(&store::placeholder("out"), &format!("{STORE}{out}"));
    rewrite(&logical, paths)
}

/// The environment of a relocated builder. Nix resolves placeholders in names
/// too, which can make two names equal. It then passes both, which a map
/// cannot hold.
fn relocate_env(
    env: &BTreeMap<String, String>,
    out: &str,
    paths: &BTreeMap<&str, &str>,
) -> Result<BTreeMap<String, String>, BuildError> {
    let mut relocated = BTreeMap::new();
    for (name, value) in env {
        let key = relocate(name, out, paths)?;
        if relocated
            .insert(key, relocate(value, out, paths)?)
            .is_some()
        {
            return Err(Unsupported(format!(
                "variable {name:?} has the same name as another one"
            )));
        }
    }
    Ok(relocated)
}

struct Bindings<'a> {
    prefix: &'a str,
    paths: BTreeMap<&'a str, &'a str>,
    inputs: Vec<PathBuf>,
}

fn validate_staged<'a>(
    store: &'a Path,
    staged: impl IntoIterator<Item = &'a StagedInput>,
) -> Result<Bindings<'a>, BuildError> {
    let prefix = physical(store)?;
    if !store.is_dir() || store.is_symlink() {
        return Err(Invalid("expected a private store directory".into()));
    }
    let mut bindings = BTreeMap::new();
    let mut receipts = BTreeMap::new();
    let mut roots = BTreeSet::new();
    for item in staged {
        check_name(&item.store_name)?;
        let path = physical(&item.path)?;
        if matches!(&item.input, Input::Source(src) if src != &item.store_name)
            || !item.path.starts_with(store)
            || item.path == store
        {
            return Err(Invalid(format!("invalid binding for {:?}", item.input)));
        }
        // Multiple derivation edges can resolve to one fixed-output
        // artifact. Its store name, location and receipt must all agree.
        let name = item.store_name.as_str();
        let receipt = (name, item.receipt_sha256, &item.closure);
        if bindings.insert(name, path).is_some_and(|old| old != path)
            || receipts
                .insert(path, receipt)
                .is_some_and(|old| old != receipt)
        {
            return Err(Invalid(format!("conflicting staging for {name}")));
        }
        roots.insert(item.path.clone());
        roots.extend(item.closure.iter().cloned());
    }
    let inputs: Vec<_> = roots.into_iter().collect();
    for root in &inputs {
        physical(root)?;
        if !root.starts_with(store) || root == store {
            return Err(Invalid(format!(
                "outside private store: {}",
                root.display()
            )));
        }
        let meta = root.symlink_metadata()?;
        if !(meta.is_file()
            || meta.is_dir()
            || (meta.is_symlink() && crate::paths::resolve(root, &inputs).is_ok()))
        {
            return Err(Invalid(format!("invalid staged root {}", root.display())));
        }
    }
    Ok(Bindings {
        prefix,
        paths: bindings,
        inputs,
    })
}

impl BuildPlan {
    /// Prepare a native, single-output plan from official v4 derivation JSON.
    /// The store must be an existing canonical private directory. Bind exactly
    /// the direct inputs, in any order. No builder runs during preparation.
    /// Prefixes and staged paths must be canonical and use only letters and
    /// digits in any script, common combining accents, slash, dot,
    /// underscore, plus and hyphen, none of them special in shell text, to
    /// allow literal substitution in scripts.
    pub fn from_json(
        json: &[u8],
        store: &Path,
        staged: &[StagedInput],
    ) -> Result<Self, BuildError> {
        Self::prepare(json, store, staged, false)
    }

    pub(super) fn prepare(
        json: &[u8],
        store: &Path,
        staged: &[StagedInput],
        isolated: bool,
    ) -> Result<Self, BuildError> {
        let doc: Document = serde_json::from_slice(json)?;
        if doc.version != 4 || doc.derivations.len() != 1 {
            return Err(Unsupported("expected one v4 derivation".into()));
        }
        let (name, drv) = doc.derivations.into_iter().next().unwrap();
        drv.validate_without_build_files(&name)?;
        Self::prepare_one(&drv, json, store, staged.iter().collect(), isolated)
    }

    fn prepare_one(
        drv: &Derivation,
        identity: &[u8],
        store: &Path,
        mut staged: Vec<&StagedInput>,
        isolated: bool,
    ) -> Result<Self, BuildError> {
        let out = drv.outputs["out"].path.as_str();
        let Bindings {
            prefix,
            mut paths,
            inputs,
        } = validate_staged(store, staged.iter().copied())?;
        let mut required = drv.inputs.required()?;
        for item in &staged {
            if !required.remove(&item.input) || item.store_name == out {
                return Err(Invalid(format!("invalid binding for {:?}", item.input)));
            }
        }
        if let Some(input) = required.first() {
            return Err(Invalid(format!("missing binding for {input:?}")));
        }
        staged.sort_by_key(|i| &i.input);
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(
            if !isolated {
                "mise-pkg-nix-build-v4"
            } else if cfg!(target_os = "macos") {
                "mise-pkg-nix-build-seatbelt-v3"
            } else {
                "mise-pkg-nix-build-bwrap-v4"
            },
            prefix,
            staged,
        ))?);
        hash.update(identity);
        let id = hex::encode(hash.finalize());
        let directory = store.join(&id);
        let output = directory.join("out");
        let builder = PathBuf::from(rewrite(&drv.builder, &paths)?);
        if !crate::paths::resolve(&builder, &inputs).is_ok_and(|p| p.is_file()) {
            return Err(Invalid("expected a builder in the staged closure".into()));
        }
        paths.insert(out, output.to_str().unwrap());
        let args = drv
            .args
            .iter()
            .map(|arg| relocate(arg, out, &paths))
            .collect::<Result<_, _>>()?;
        let env = relocate_env(&drv.env, out, &paths)?;
        Ok(Self {
            id,
            isolated,
            directory,
            builder,
            builder_sha256: None,
            args,
            env,
            inputs,
        })
    }
}

/// What a derivation is validated for.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn validate_store_build_json(name: &str, text: &str) -> Result<(), BuildError> {
    Derivation::parse(name, text)?.validate_store_build(name)
}

/// Fail if the builder of this fixed output could not start with the
/// environment of this process: it may ask for Go modules that the user's Go
/// settings keep private, would get a secret, or would go around the user's
/// proxy or can't reach it. `path` is that of the derivation. This looks up no host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_fixed_builder(path: &str, name: &str, text: &str) -> Result<(), BuildError> {
    let drv = Derivation::parse_fixed(name, text)?;
    if let Some(builder) = go_builder::GoBuilder::new(path, &drv) {
        builder.check(|name| std::env::var_os(name))?;
    }
    drv.check_impure_values(host_value, proxy::Lookup::No)
}

/// A variable of the host, for a builder.
fn host_value(name: &str) -> Option<String> {
    Some(std::env::var_os(name)?.to_string_lossy().into_owned())
}

/// Whether building this derivation runs a program. If not, it is done here.
pub(crate) fn runs_program(json: &serde_json::Value) -> bool {
    json["builder"] != channel::BUILDER
}

/// Whether the builder of a fixed-output derivation can run, or why not.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn validate_fixed_build_json(name: &str, text: &str) -> Result<(), BuildError> {
    Derivation::parse_fixed(name, text)?.validate_store_build(name)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// A build in the Linux program sandbox, which does not audit the
    /// legacy reference lists.
    Build,
    /// A store-path build, which audits the legacy reference lists and may
    /// grant the configd profile.
    StoreBuild,
    /// A development shell's root, which is never built.
    DevRoot,
}

/// A system file that ordinary Darwin stdenv declares in `__impureHostDeps`
/// even for a pure build.
/// The one non-empty `__sandboxProfile` accepted: nixpkgs' Python packages
/// on Darwin add it, as Python looks up proxy settings through the system
/// configuration service. Only this exact rule, surrounded by whitespace or
/// not, maps to a fixed Seatbelt rule: profile text from a derivation never
/// reaches the sandbox.
pub(crate) fn configd_profile(profile: &str) -> bool {
    profile.trim() == r#"(allow mach-lookup (global-name "com.apple.SystemConfiguration.configd"))"#
}

fn darwin_host_dep(path: &str) -> bool {
    matches!(
        path,
        "/bin/sh"
            | "/usr/lib/libSystem.B.dylib"
            | "/usr/lib/system/libunc.dylib"
            | "/dev/zero"
            | "/dev/random"
            | "/dev/urandom"
    )
}

#[cfg(all(test, unix))]
mod path_tests {
    use super::*;

    #[test]
    fn private_paths_accept_what_relocation_accepts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["jos\u{e9}", "\u{6f22}\u{5b57}", "a.b_c-d+e"] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            assert!(physical(&dir).is_ok(), "{name}");
        }
        for name in ["a b", "a$b", "a;b", "a'b"] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            assert!(physical(&dir).is_err(), "{name}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_builder_gets_only_plain_proxy_addresses() {
        for (name, value) in [
            ("https_proxy", "http://proxy.example:3128"),
            ("https_proxy", "http://proxy.example:3128/"),
            ("HTTP_PROXY", "proxy.example:3128"),
            ("all_proxy", "socks5h://[::1]:1080"),
            ("ftp_proxy", ""),
            ("no_proxy", "localhost,.example.org,10.0.0.0/8"),
            ("GOPROXY", "https://proxy.golang.org,direct"),
            (
                "GOPROXY",
                "https://go.example/|https://proxy.golang.org, off",
            ),
        ] {
            check_impure_value(name, value).unwrap();
        }
        for (name, value) in [
            ("https_proxy", "http://user:pass/word@proxy.example:3128"),
            ("https_proxy", "http://proxy.example:3128/secret"),
            ("HTTP_PROXY", "proxy.example:3128/secret"),
            ("ALL_PROXY", "socks5://proxy.example?secret"),
            ("all_proxy", "user@proxy.example"),
            ("ftp_proxy", "http://proxy.example/#secret"),
            ("GOPROXY", "https://token@go.example,direct"),
            ("GOPROXY", "https://go.example/secret"),
            ("GOPROXY", "https://go.example/secret/,direct"),
            (
                "GOPROXY",
                "https://proxy.golang.org,https://go.example/secret",
            ),
            (
                "GOPROXY",
                "https://proxy.golang.org|https://go.example/secret",
            ),
            ("GOPROXY", "https://go.example?key=secret"),
            ("GOPROXY", "https://go.example/#secret"),
            ("GOPROXY", "https://go.example//"),
            ("GOPROXY", "go.example/secret://go.example"),
            ("GOPROXY", "file:///home/user/secret"),
        ] {
            let error = check_impure_value(name, value).unwrap_err().to_string();
            assert!(
                error.contains(name) && !error.contains(value) && !error.contains("secret"),
                "{error}"
            );
        }
    }
}
