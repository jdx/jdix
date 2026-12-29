//! Native realization of the fixed-output derivation with the dependencies of
//! nixpkgs' `buildGoModule` (`*-go-modules.drv`), without running Go or giving
//! any sandbox network access.
//!
//! The builder runs `go mod vendor`, which copies every package that the main
//! module needs to `vendor`, see <https://go.dev/ref/mod#go-mod-vendor>. Which
//! packages those are follows from the imports in the source and in the modules
//! that `go.mod` selects, so that is all worked out here. With `proxyVendor` it
//! runs `go mod download` instead, and the output is Go's module cache.
//!
//! The modules come from the public Go module proxy, so the host has to approve
//! each of them. Each has a hash in `go.sum`, and the caller checks the NAR hash
//! of the output against the derivation's pinned `outputHash`.

use super::deps::Attributes;
use super::deps::Context;
use super::go_proxy::PublicGoProxy;
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, source_input,
    source_root, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod budget;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod download;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod embed;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod gomod;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod loader;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod patches;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod source;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tree;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod vendor;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod walk;

const HOOK: &str = "buildGoModule";

// The phases of nixpkgs since October 2020, as `one_line` writes them.
const CONFIGURE: &str = "runHook preConfigure export GOCACHE=$TMPDIR/go-cache \
    export GOPATH=\"$TMPDIR/go\" cd \"";
const DELETE_VENDOR: &str = "if [ ! -d vendor ]; then \
    echo \"vendor folder does not exist, 'deleteVendor' is not needed\" exit 10 \
    else rm -rf vendor fi ";
const CERTIFICATES: &str = "export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE ";
const VENDOR: &str = "if (( \"${NIX_DEBUG:-0}\" >= 1 )); then goModVendorFlags+=(-v) fi \
    go mod vendor \"${goModVendorFlags[@]}\" mkdir -p vendor runHook postBuild";
const PLAIN_VENDOR: &str = "go mod vendor mkdir -p vendor runHook postBuild";

/// What the builder runs, and so what is in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    /// `go mod vendor`: a `vendor` directory.
    Vendor,
    /// `go mod download`: the files that a module proxy has.
    Download,
}

/// The parts of the phases that changed. All stop if the source has a `vendor`
/// directory. Only the later ones stop if there is nothing to vendor, but that
/// is always refused here.
struct Phases {
    command: Command,
    no_vendor: &'static str,
    run: &'static str,
    install: &'static str,
    /// Whether they can lack `CERTIFICATES`.
    plain: bool,
    /// Whether they can have it, as they do since August 2024.
    certificates: bool,
}

macro_rules! no_vendor {
    ($set:literal) => {
        concat!(
            "if [ -d vendor ]; then echo \"vendor folder exists, please set ",
            $set,
            " in your expression\" exit 10 fi "
        )
    };
}

macro_rules! not_empty {
    ($set:literal) => {
        concat!(
            "if ! [ \"$(ls -A $out)\" ]; then echo \"vendor folder is empty, please set ",
            $set,
            " in your expression\" exit 10 fi "
        )
    };
}

macro_rules! install {
    ($set:literal) => {
        concat!(
            "runHook preInstall cp -r --reflink=auto vendor $out ",
            not_empty!($set),
            "runHook postInstall"
        )
    };
}

macro_rules! download {
    ($gopath:literal) => {
        concat!(
            "mkdir -p \"",
            $gopath,
            "/pkg/mod/cache/download\" go mod download mkdir -p vendor runHook postBuild"
        )
    };
}

macro_rules! install_download {
    ($gopath:literal, $check:expr) => {
        concat!(
            "runHook preInstall rm -rf \"",
            $gopath,
            "/pkg/mod/cache/download/sumdb\" cp -r --reflink=auto \"",
            $gopath,
            "/pkg/mod/cache/download\" $out ",
            $check,
            "runHook postInstall"
        )
    };
}

const PLAIN_INSTALL: &str = "runHook preInstall cp -r --reflink=auto vendor $out \
    runHook postInstall";

const COMMENTED_INSTALL: &str = "runHook preInstall \
    # remove cached lookup results and tiles\n cp -r --reflink=auto vendor $out \
    runHook postInstall";

const PHASES: [Phases; 11] = [
    // 0ba51a51f8 (2023-05-26), 23.11 and later.
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorHash = null;'"),
        run: VENDOR,
        install: install!("'vendorHash = null;'"),
        plain: true,
        certificates: true,
    },
    // 3feeedb5e2 (2023-02-06), 23.05.
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorHash = null;' or 'vendorSha256 = null;'"),
        run: VENDOR,
        install: install!("'vendorHash = null;' or 'vendorSha256 = null;'"),
        plain: true,
        certificates: false,
    },
    // 0d5c464ad6 (2022-08-01), 22.11.
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorHash = null;' or 'vendorSha256 = null;'"),
        run: VENDOR,
        install: PLAIN_INSTALL,
        plain: true,
        certificates: false,
    },
    // 06e270fd51 (2022-07-31).
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorSha256 = null;'"),
        run: VENDOR,
        install: PLAIN_INSTALL,
        plain: true,
        certificates: false,
    },
    // a4461b97c6 (2021-08-05), 21.11 and 22.05.
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorSha256 = null;'"),
        run: PLAIN_VENDOR,
        install: PLAIN_INSTALL,
        plain: true,
        certificates: false,
    },
    // 092aa94ca7 (2020-10-27), 21.05.
    Phases {
        command: Command::Vendor,
        no_vendor: no_vendor!("'vendorSha256 = null;'"),
        run: PLAIN_VENDOR,
        install: COMMENTED_INSTALL,
        plain: true,
        certificates: false,
    },
    // `proxyVendor`: 3b0d5f365e (2025-01-01), 25.05 and later.
    Phases {
        command: Command::Download,
        no_vendor: no_vendor!("'vendorHash = null;'"),
        run: download!("$GOPATH"),
        install: install_download!("$GOPATH", not_empty!("'vendorHash = null;'")),
        plain: false,
        certificates: true,
    },
    // 0ba51a51f8 (2023-05-26), 23.11 to 24.11.
    Phases {
        command: Command::Download,
        no_vendor: no_vendor!("'vendorHash = null;'"),
        run: download!("${GOPATH}"),
        install: install_download!("${GOPATH}", not_empty!("'vendorHash = null;'")),
        plain: true,
        certificates: true,
    },
    // 3feeedb5e2 (2023-02-06), 23.05.
    Phases {
        command: Command::Download,
        no_vendor: no_vendor!("'vendorHash = null;' or 'vendorSha256 = null;'"),
        run: download!("${GOPATH}"),
        install: install_download!(
            "${GOPATH}",
            not_empty!("'vendorHash = null;' or 'vendorSha256 = null;'")
        ),
        plain: true,
        certificates: false,
    },
    // 0d5c464ad6 (2022-08-01), 22.11.
    Phases {
        command: Command::Download,
        no_vendor: no_vendor!("'vendorHash = null;' or 'vendorSha256 = null;'"),
        run: download!("${GOPATH}"),
        install: install_download!("${GOPATH}", ""),
        plain: true,
        certificates: false,
    },
    // a4461b97c6 (2021-08-05), 21.11 and 22.05.
    Phases {
        command: Command::Download,
        no_vendor: no_vendor!("'vendorSha256 = null;'"),
        run: download!("${GOPATH}"),
        install: install_download!("${GOPATH}", ""),
        plain: true,
        certificates: false,
    },
];

/// Before Go 1.16 packages could not embed files, and `go mod vendor` was not
/// compared with what is written here.
const OLDEST_GO: u32 = 16;

#[derive(Clone, Debug)]
pub(super) struct GoModules {
    command: Command,
    src: SourceInput,
    /// The main module's directory in `src`, `""` for its root.
    dir: String,
    /// Patches for the source, which are applied in its directory `patch_dir`.
    patches: Vec<SourceInput>,
    patch_dir: String,
    /// `deleteVendor`: ignore the `vendor` directory in the source.
    delete_vendor: bool,
    /// Whether `GOWORK=off` is set.
    ignore_workspace: bool,
    /// The minor version of Go 1, if it is known.
    go: Option<u32>,
    /// Phases and hooks of the package that are not run here. They seldom change
    /// what is vendored, and the output's hash tells.
    hooks: Vec<&'static str>,
}

impl GoModules {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        std::iter::once(&self.src).chain(&self.patches).collect()
    }

    /// For an output that a receipt lists. jdix 1.9 and earlier read no patch, so
    /// their plans did not ask the binary cache for one, and a replay can't. Nothing
    /// is patched again. Keep those that were asked for, as the inputs of a replay
    /// have to be those of its receipt.
    pub(super) fn keep_recorded_patches(&mut self, narinfos: &BTreeMap<String, Option<String>>) {
        self.patches.retain(|patch| {
            let hash = patch.name.split_once('-').map(|(hash, _)| hash);
            hash.is_some_and(|hash| narinfos.contains_key(&format!("{hash}.narinfo")))
        });
    }

    /// Whether some of the output has no hash of its own.
    pub(super) fn is_download(&self) -> bool {
        self.command == Command::Download
    }

    /// What to add to a hash mismatch.
    fn ignored(&self) -> Option<String> {
        (!self.hooks.is_empty())
            .then(|| format!("{HOOK} {} did not run here", self.hooks.join(" and ")))
    }
}

/// Recognize the `goModules` of nixpkgs' `buildGoModule`, with or without
/// structured attributes: a stdenv derivation whose build phase vendors.
pub(super) fn recipe(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    let phase = attrs.get("buildPhase").ok()?;
    ["go mod vendor", "go mod download"]
        .iter()
        .any(|command| phase.contains(command))
        .then(|| {
            Ok(Recipe {
                urls: Vec::new(),
                mirrors: None,
                kind: Kind::GoModules(Box::new(parse(&attrs, method, inputs, input_outputs)?)),
                // A module without an approval can be refused after others were
                // downloaded, and then no sibling is asked.
                fallback: true,
            })
        })
}

fn parse(
    attrs: &Attributes<'_>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<GoModules, String> {
    if method != Method::Nar {
        return Err(format!("{HOOK} requires a recursive output"));
    }
    let phase = |key: &str| Ok::<_, String>(one_line(&attrs.get(key)?));
    let build = phase("buildPhase")?;
    let unsupported = |key: &str| format!("unsupported {HOOK} {key}");
    let bad_build = || unsupported("buildPhase");
    let build = build
        .strip_prefix("runHook preBuild ")
        .ok_or_else(bad_build)?;
    let (delete_vendor, build) = match build.strip_prefix(DELETE_VENDOR) {
        Some(rest) => (true, rest),
        None => (false, build),
    };
    let is_build = |phases: &&Phases| {
        build.strip_prefix(phases.no_vendor).is_some_and(|build| {
            let certificates = build.strip_prefix(CERTIFICATES) == Some(phases.run);
            (phases.plain && build == phases.run) || (phases.certificates && certificates)
        })
    };
    if !PHASES.iter().any(|phases| is_build(&phases)) {
        return Err(bad_build());
    }
    let install = phase("installPhase")?;
    let phases = PHASES
        .iter()
        .find(|phases| is_build(phases) && phases.install == install)
        .ok_or_else(|| unsupported("installPhase"))?;
    if !attrs.flag("dontFixup")? {
        return Err(format!("{HOOK} requires dontFixup"));
    }
    if !attrs.get("goModVendorFlags")?.is_empty() {
        return Err(format!("{HOOK} goModVendorFlags is unsupported"));
    }
    let configure = phase("configurePhase")?;
    let mod_root = configure
        .strip_prefix(CONFIGURE)
        .and_then(|rest| rest.strip_suffix("\" runHook postConfigure"))
        .ok_or_else(|| unsupported("configurePhase"))?;
    let mod_root = match mod_root {
        "$modRoot" => attrs.get("modRoot")?,
        // Before the attribute there was only its value.
        path => path.to_owned(),
    };
    let src = attrs.get("src")?;
    let src = source_input(&src, inputs, input_outputs)
        .ok_or_else(|| format!("{HOOK} requires src among the inputs"))?;
    let root = attrs.get("sourceRoot")?;
    let source_root = source_root(&root, &src).ok_or_else(|| unsupported("sourceRoot"))?;
    let add = |mut dir: Vec<String>, path: &str| {
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => return Err(unsupported("modRoot")),
                part if part.contains(['$', '`', '\\', '"']) => {
                    return Err(unsupported("modRoot"));
                }
                part => dir.push(part.to_owned()),
            }
        }
        Ok(dir)
    };
    // Patches are applied before the builder goes to `modRoot`.
    let patch_dir = add(Vec::new(), source_root)?;
    let dir = add(patch_dir.clone(), &mod_root)?;
    if mod_root.starts_with('/') {
        return Err(unsupported("modRoot"));
    }
    let ignore_workspace = match attrs.get("GOWORK")?.as_str() {
        "" => false,
        "off" => true,
        _ => return Err(format!("{HOOK} GOWORK is unsupported")),
    };
    let go = go_version(&attrs.get("nativeBuildInputs")?);
    if let Some(minor @ ..OLDEST_GO) = go {
        return Err(format!("{HOOK} with Go 1.{minor} is unsupported"));
    }
    // An unknown Go is taken for a recent one, which an older nixpkgs lacks.
    // Go's metadata files differ among recent ones too.
    if go.is_none() && (!phases.certificates || phases.command == Command::Download) {
        return Err(format!("{HOOK} with an unknown version of Go"));
    }
    let patches = patch_inputs(attrs, inputs, input_outputs)?;
    let mut hooks = Vec::new();
    for key in STDENV_HOOKS {
        if key == "patches" && patches.is_some() {
            continue;
        }
        if !matches!(key, "configurePhase" | "installPhase" | "sourceRoot")
            && !attrs.get(key)?.trim().is_empty()
        {
            hooks.push(key);
        }
    }
    Ok(GoModules {
        command: phases.command,
        src,
        dir: dir.join("/"),
        patches: patches.unwrap_or_default(),
        patch_dir: patch_dir.join("/"),
        delete_vendor,
        ignore_workspace,
        go,
        hooks,
    })
}

/// The patches that stdenv applies itself, or `None` if they are something that is
/// left out here: compressed ones, those with other flags than `-p1`, or if the
/// package changes how it unpacks or patches.
fn patch_inputs(
    attrs: &Attributes<'_>,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Option<Vec<SourceInput>>, String> {
    for key in [
        "dontPatch",
        "patchPhase",
        "unpackPhase",
        "setSourceRoot",
        "phases",
        "prePhases",
    ] {
        if !attrs.get(key)?.trim().is_empty() {
            return Ok(None);
        }
    }
    if !matches!(attrs.get("patchFlags")?.trim(), "" | "-p1") {
        return Ok(None);
    }
    let compressed = |path: &str| {
        [".gz", ".bz2", ".xz", ".lzma"]
            .iter()
            .any(|end| path.ends_with(end))
    };
    Ok(attrs
        .get("patches")?
        .split_ascii_whitespace()
        .map(|path| source_input(path, inputs, input_outputs).filter(|_| !compressed(path)))
        .collect())
}

/// A phase with one space for all blanks, except that a comment keeps the end of
/// its line.
fn one_line(phase: &str) -> String {
    let mut text = String::new();
    for line in phase.lines() {
        for word in line.split_whitespace() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(word);
        }
        if line.trim_start().starts_with('#') {
            text.push('\n');
        }
    }
    text
}

/// The minor version of the first `go-1.N.P` among store paths.
fn go_version(tools: &str) -> Option<u32> {
    tools
        .split_ascii_whitespace()
        .filter_map(|path| path.strip_prefix(STORE))
        .filter(|name| check_name(name).is_ok())
        .find_map(|name| {
            let version = name.split_once('-')?.1.strip_prefix("go-1.")?;
            let end = version.find(|c: char| !c.is_ascii_digit());
            version[..end.unwrap_or(version.len())].parse().ok()
        })
}

/// Why there is no vendor directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
enum Stop {
    /// Go would fail too, or it is not supported here.
    Reason(String),
    /// The source or a module goes over a limit.
    Limit(String),
    /// The host does not let the proxy know of this module.
    Unapproved(String),
    Error(BuildError),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Stop {
    /// Put `place` in front of the reason.
    fn in_file(self, place: impl std::fmt::Display) -> Self {
        match self {
            Self::Reason(reason) => Self::Reason(format!("{place} {reason}")),
            Self::Limit(reason) => Self::Limit(format!("{place} {reason}")),
            other => other,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Self::Reason(reason)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<BuildError> for Stop {
    fn from(error: BuildError) -> Self {
        Self::Error(error)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl From<std::io::Error> for Stop {
    fn from(error: std::io::Error) -> Self {
        Self::Error(error.into())
    }
}

/// The `go.sum` of the main module, read as [Loader::open] reads it. `None` if
/// there is none, or if the source cannot be used.
///
/// [Loader::open]: loader::Loader::open
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn go_sum(modules: &GoModules, pool: &Pool) -> Option<Vec<u8>> {
    let source = &pool.get(&modules.src.name)?.path;
    if !std::fs::symlink_metadata(source).ok()?.is_dir() {
        return None;
    }
    let patched = patches::apply(modules, source, pool).ok()?;
    if let Some(text) = patched.get(&embed::join(&modules.dir, "go.sum")) {
        return text.map(<[u8]>::to_vec);
    }
    let budget = std::rc::Rc::new(budget::Budget::new());
    let tree = tree::Directory::new(source, &modules.dir, &budget).ok()??;
    let tree = tree::Tree::Directory(tree);
    let is_file = tree.is_file("go.sum").ok()?;
    is_file.then(|| tree.read("go.sum").ok()).flatten()
}

/// The paths of the modules that `go.mod` requires, after its `replace`
/// directives. `None` if it can leave out one that the build asks for: that is
/// so before Go 1.17, if a hook can change it, or with `go mod download`, which
/// also reads the `go.mod` files that a dependency for an older Go requires.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn required(modules: &GoModules, pool: &Pool) -> Option<BTreeSet<String>> {
    let old = modules.go.is_none_or(|minor| minor < 17);
    if old || modules.is_download() || !modules.hooks.is_empty() {
        return None;
    }
    let source = &pool.get(&modules.src.name)?.path;
    let patched = patches::apply(modules, source, pool).ok()?;
    if patched.partial {
        return None;
    }
    let budget = std::rc::Rc::new(budget::Budget::new());
    let text = match patched.get(&embed::join(&modules.dir, "go.mod")) {
        Some(text) => text?.to_vec(),
        None => {
            let tree = tree::Directory::new(source, &modules.dir, &budget).ok()??;
            tree::Tree::Directory(tree).read("go.mod").ok()?
        }
    };
    let main = gomod::GoMod::parse(&text, &budget).ok()?;
    let paths = main.require.iter().filter_map(|module| {
        match main.replacement(module) {
            // A directory of the source.
            Some(new) if new.version.is_empty() => None,
            new => Some(new.unwrap_or(module).path.clone()),
        }
    });
    main.at_least(17).then(|| paths.collect())
}

/// Realize the output at `out_path`, and return what to add to a hash mismatch.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn realize(
    drv: &str,
    modules: &GoModules,
    pool: &Pool,
    out_path: &Path,
    policy: &PublicGoProxy,
    upstream: &mut super::Upstream<'_>,
) -> Result<Option<String>, BuildError> {
    let context = Context { drv, hook: HOOK };
    let src = &modules.src.name;
    let src = pool
        .get(src)
        .ok_or_else(|| BuildError::Invalid(format!("missing Go input {STORE}{src}")))?;
    if !std::fs::symlink_metadata(&src.path)?.is_dir() {
        return Err(context.unsupported("requires a directory src"));
    }
    let reason = |stop| match stop {
        Stop::Reason(reason) => context.failed(format!("{HOOK}: {reason}")),
        Stop::Limit(reason) => context.unsupported(&reason),
        Stop::Unapproved(module) => context.unsupported(&format!(
            "requires host approval to get {module} from the public Go proxy"
        )),
        Stop::Error(error) => error,
    };
    let patched = patches::apply(modules, &src.path, pool).map_err(reason)?;
    let mut modules = modules.clone();
    if patched.partial {
        modules.hooks.push("patches");
    }
    let modules = &modules;
    let scratch;
    let source = if patched.is_empty() {
        &src.path
    } else {
        scratch = tempfile::tempdir_in(out_path.parent().unwrap_or(out_path))?;
        let source = scratch.path().join("source");
        patched.write(&src.path, &source)?;
        &source.clone()
    };
    let unpinned = match modules.command {
        Command::Vendor => {
            vendor::vendor(modules, source, out_path, policy, upstream).map(|()| None)
        }
        Command::Download => download::download(modules, source, out_path, policy, upstream)
            .map(|modules| Some(download::unpinned(&modules))),
    };
    let unpinned = unpinned.map_err(reason)?;
    let notes: Vec<_> = modules.ignored().into_iter().chain(unpinned).collect();
    Ok((!notes.is_empty()).then(|| notes.join("; ")))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn realize(
    drv: &str,
    _: &GoModules,
    _: &Pool,
    _: &Path,
    _: &PublicGoProxy,
    _: &mut super::Upstream<'_>,
) -> Result<Option<String>, BuildError> {
    let context = Context { drv, hook: HOOK };
    Err(context.unsupported("requires Linux or macOS"))
}
