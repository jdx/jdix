//! Builds that see verified, unrelocated inputs at their original store paths.

#[cfg(feature = "runtime")]
use super::Document;
use super::OutputChecks;
use super::channel::{self, Channel};
use super::references::{self, Graphs};
use super::structured;
use super::{Derivation, STORE, check_name, name_byte};
use crate::{BuildError, Input, check_sandbox};
use BuildError::{Invalid, Unsupported};
use jdix_store::system;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod audit;
#[cfg(target_os = "macos")]
mod darwin;
mod log;
pub(super) mod mounts;
#[cfg(target_os = "linux")]
mod unsandboxed;
mod variables;

#[cfg(target_os = "macos")]
pub use darwin::stop::stop_builds;
pub(crate) use jdix_store::identity::placeholder;
pub(crate) use mounts::check_sandbox_paths;
use variables::Variables;
pub(super) use variables::{Placeholders, attribute_files, check_names};

// v2: placeholders resolve to the output path, and structured attributes
// reach the builder through files. v3: every output of a derivation. v4:
// placeholders in variable names, and Nix's rules for `passAsFile`.
#[cfg(not(target_os = "macos"))]
const POLICY: &str = "mise-pkg-nix-build-store-v4";
// macOS builds in a relocated copy of the closure and restores the outputs.
// v2 changes the same as v4 above.
#[cfg(target_os = "macos")]
const POLICY: &str = "mise-pkg-nix-build-store-darwin-v2";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// A verified, unrelocated Nix store object in a private directory, such as an
/// object installed by `jdix_store::Client::install_verbatim`. Builds
/// mount it read-only at its original store path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalObject {
    /// Original absolute store path, `/nix/store/<hash>-<name>`.
    pub store_path: String,
    /// SHA-256 of the object's NAR in Nix's `sha256:<base32>` format. It is
    /// the object's identity in recipe IDs and relocation aliases.
    pub nar_hash: String,
    /// Canonical private path of the object root: a directory, or a regular
    /// file for a file object. jdix-store installs both at
    /// `<store>/<hash>-<name>`.
    ///
    /// As in Nix, its directories have mode 0555, so [std::fs::remove_dir_all]
    /// can't remove it. Use [jdix_relocate::remove_tree]. Only outputs built
    /// by jdix 1.3 or earlier can have other modes.
    pub path: PathBuf,
    /// Complete store paths this object references. A self-reference is allowed.
    pub references: BTreeSet<String>,
}

/// Verified objects and bindings for builds that use original store paths.
#[derive(Debug, Clone, Default)]
pub struct StoreInputs {
    /// Every object a build may mount: the bound inputs, the sources of sandbox
    /// paths and their complete reference closures. Unused objects are ignored.
    pub objects: Vec<LocalObject>,
    /// The original store path bound to each direct input edge, sources and
    /// external derivation outputs alike. The derivation does not contain this
    /// mapping. The caller must authenticate it.
    pub bindings: BTreeMap<Input, String>,
    /// Extra read-only mounts outside the store, like Nix's `sandbox-paths`.
    /// Maps an absolute sandbox path to a store path in `objects`, optionally
    /// with a suffix inside the object, for example `/bin/sh` to
    /// `/nix/store/<hash>-busybox/bin/busybox`. The object's closure is mounted
    /// as well. Paths under `/nix`, `/build`, `/proc`, `/dev` and `/etc` are
    /// reserved.
    pub sandbox_paths: BTreeMap<String, String>,
    /// Parallelism exposed to builders as `NIX_BUILD_CORES`. `0` means every
    /// available CPU, as in Nix. With `None`, a [crate::BuildGraph] shares
    /// the available CPUs between the builds it runs at once, and a single
    /// [StorePlan] gets `1`. Not part of the recipe ID or build directory.
    pub cores: Option<u32>,
}

/// Whether a build failed only because the host stopped it, which says nothing about
/// the build.
pub(super) fn is_stopped(error: &BuildError) -> bool {
    #[cfg(target_os = "macos")]
    return darwin::stop::is_stopped(error);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = error;
        false
    }
}

/// One isolated build that sees its inputs at their original store paths:
/// mounted there under Linux Bubblewrap, or relocated on macOS to a private
/// store directory exactly as long as `/nix/store` under Seatbelt.
#[derive(Debug)]
pub struct StorePlan {
    pub(crate) id: String,
    pub(crate) directory: PathBuf,
    /// Every output name and its store base name.
    pub(crate) outputs: BTreeMap<String, String>,
    pub(crate) builder: String,
    /// The derivation is for i686-linux: like Nix, run its builder with the
    /// 32-bit personality, under which `uname -m` prints `i686`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) linux32: bool,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    /// Structured attributes or ordinary `passAsFile` values and reference
    /// graphs, relative to /build.
    pub(crate) build_files: Vec<(String, String)>,
    /// Structured attributes whose files [Self::render_graphs] still has to
    /// add, since it reads every object of their reference graphs.
    pub(crate) graphs: Option<StructuredGraphs>,
    /// Variables that jdix itself set to `/build` or a path below it, never
    /// one the derivation sets. macOS moves the build directory and rewrites
    /// only these.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) build_paths: BTreeSet<String>,
    /// The checks each output must pass, by output name.
    pub(crate) checks: BTreeMap<String, OutputChecks>,
    /// Mounted objects by base name, closed under references.
    pub(crate) closure: BTreeMap<String, LocalObject>,
    /// Those of [Self::closure] known to be outputs of input-addressed derivations,
    /// whether they were built here or downloaded.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) derived: BTreeSet<String>,
    /// Sandbox path and the resolved private source.
    pub(crate) sandbox_paths: Vec<(String, PathBuf)>,
    /// Outputs that are already valid, such as a cached `dev` of a
    /// derivation whose `out` is missing. The builder still creates them,
    /// but like Nix, the result keeps the existing objects. Their closures,
    /// by base name, are never mounted.
    pub(crate) kept: BTreeSet<String>,
    pub(crate) kept_closure: BTreeMap<String, LocalObject>,
    /// The derivation asks for the system configuration service, see
    /// [crate::derivation::configd_profile]. Read from the derivation, not
    /// the builder environment, which `passAsFile` can move it out of.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) configd: bool,
    /// The hash of a fixed output. Its builder has network access, and
    /// [Self::audit] holds the result to the hash.
    pub(crate) pin: Option<crate::derivation::Pin>,
    /// The variables such a builder gets from the host.
    pub(crate) host_variables: Vec<String>,
    /// Whether such a builder may get Go modules.
    pub(crate) go: Option<super::go_builder::GoBuilder>,
    /// What such a builder downloads with, if it may not use proxies.
    pub(crate) downloader: Option<super::proxy::Downloader>,
    /// What to unpack here instead of running a builder.
    pub(crate) channel: Option<Channel>,
    /// Gives such a builder its network.
    #[cfg(target_os = "linux")]
    pub(crate) network: Option<crate::sandbox::NetworkHelper>,
}

/// Structured attributes with an `exportReferencesGraph`.
#[derive(Debug)]
pub(crate) struct StructuredGraphs {
    attrs: serde_json::Map<String, serde_json::Value>,
    graphs: Graphs,
    /// Mounted outputs known to be input-addressed, by base name.
    input_addressed: BTreeSet<String>,
}

/// One output of a successful build, still at its original store path
/// internally.
#[derive(Debug, Clone)]
pub struct StoreOutput {
    /// The private output tree, its NAR hash and the references found in it.
    /// The path is `<build directory>/<hash>-<name>`.
    pub object: LocalObject,
    pub recipe_id: String,
    /// The output first, then every object reachable from its references,
    /// including other outputs of the same derivation.
    pub runtime_closure: Vec<LocalObject>,
    /// Store paths the output mentions that name no input or output. They
    /// never enter the runtime closure. Like Nix, the audit looks only at the
    /// hash part: another name with the hash of an input or output references
    /// that object, and any other path is text. Relocation points them at
    /// paths that never exist and lists them in its report.
    pub dangling: BTreeSet<String>,
}

/// Every output of one build, by output name.
pub type StoreOutputs = BTreeMap<String, StoreOutput>;

/// The audited outputs of one build.
#[derive(Debug)]
pub(crate) struct Built {
    /// The NAR hash of every output the builder created, kept ones included.
    pub(crate) nar_hashes: BTreeMap<String, String>,
    /// Every output except the kept ones, by name.
    pub(crate) outputs: StoreOutputs,
}

pub(crate) fn hash_part(name: &str) -> [u8; 32] {
    name.as_bytes()[..32].try_into().unwrap()
}

pub(crate) fn store_name(path: &str) -> Result<&str, BuildError> {
    let name = path
        .strip_prefix(STORE)
        .ok_or_else(|| Invalid(format!("expected a store path: {path}")))?;
    check_name(name)?;
    Ok(name)
}

/// Absolute, canonical and outside `/nix`. The final component may be a
/// regular file.
fn canonical(path: &Path) -> Result<(), BuildError> {
    let parent = path.parent().zip(path.file_name());
    if !path.is_absolute()
        || path.starts_with("/nix")
        || !parent.is_some_and(|(dir, name)| {
            dir.canonicalize()
                .is_ok_and(|dir| dir.join(name).as_os_str() == path.as_os_str())
        })
    {
        return Err(Invalid(format!(
            "expected a canonical private path: {}",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn private_dir(path: &Path) -> Result<(), BuildError> {
    canonical(path)?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(Invalid("expected a private build directory".into()));
    }
    Ok(())
}

/// A directory of verbatim objects: a private one, or the user's
/// [jdix_store::system::SystemStore], which keeps every object at its
/// original store path. Returns whether it is the system store.
pub(crate) fn store_dir(path: &Path) -> Result<bool, BuildError> {
    if system::is_system_store(path) {
        system::SystemStore::open().map_err(io::Error::from)?;
        return Ok(true);
    }
    private_dir(path)?;
    Ok(false)
}

impl LocalObject {
    /// Whether both are the same object, wherever their copies are.
    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        self.store_path == other.store_path
            && self.nar_hash == other.nar_hash
            && self.references == other.references
    }
}

/// Whether `path` is an object at its original path in a valid system store.
fn in_system_store(path: &Path) -> Result<bool, BuildError> {
    if !path.parent().is_some_and(system::is_system_store) {
        return Ok(false);
    }
    system::SystemStore::open().map_err(io::Error::from)?;
    Ok(true)
}

pub(crate) fn check_nar_hash(hash: &str) -> bool {
    hash.strip_prefix("sha256:").is_some_and(|nix32| {
        nix32.len() == 52
            && nix32.as_bytes()[0] <= b'1'
            && nix32.bytes().all(|b| NIX32.contains(&b))
    })
}

/// Nix base32 of a digest, most significant digit first.
pub(crate) fn nix32(bytes: &[u8; 32]) -> String {
    format!("sha256:{}", nix32_digits(bytes))
}

/// [nix32] of a digest of any length, without the algorithm.
pub(crate) fn nix32_digits(bytes: &[u8]) -> String {
    let mut result = String::new();
    for bit in (0..bytes.len() * 8).step_by(5).rev() {
        let byte = bit / 8;
        let pair = u16::from_le_bytes([bytes[byte], bytes.get(byte + 1).copied().unwrap_or(0)]);
        result.push(NIX32[((pair >> (bit % 8)) & 31) as usize] as char);
    }
    result
}

/// The longest allowed object name that a greedily matched reference starts
/// with. Text may follow a store path directly, as in nixpkgs' Haskell
/// builder: `echo "Build with ${ghc}."`. Nix finds references by hash, and
/// a hash names one object.
pub(super) fn bound_name(name: &str, allowed: impl Fn(&str) -> bool) -> Option<&str> {
    (34..=name.len())
        .rev()
        .map(|end| &name[..end])
        .find(|name| allowed(name))
}

/// Byte offset and base name of each complete store reference. Relocating
/// the environment must use the same boundaries as checking its inputs.
pub(super) fn references(mut value: &str) -> Result<Vec<(usize, &str)>, BuildError> {
    let total = value.len();
    if value.contains('\0') {
        return Err(Invalid("NUL in argument or environment".into()));
    }
    let mut found = Vec::new();
    while let Some(start) = value.find(STORE) {
        let rest = &value[start + STORE.len()..];
        let len = rest.bytes().take_while(|&c| name_byte(c)).count();
        // Like Nix, treat only complete store names as references. A bare
        // mention of the store directory or a scrubbed hash is plain text.
        if check_name(&rest[..len]).is_ok() {
            found.push((total - value.len() + start, &rest[..len]));
            value = &rest[len..];
        } else {
            // Resume at the store directory's final slash, which can begin
            // another one, as in `/nix/store/nix/store/<hash>-<name>`.
            value = &value[start + STORE.len() - 1..];
        }
    }
    Ok(found)
}

/// Check a sandbox path source, a store object with an optional plain
/// relative path below it, without resolving it.
pub(super) fn check_sandbox_source(source: &str) -> Result<(), BuildError> {
    mounts::split_source(source).map(drop)
}

/// Check that the builder starts inside a mounted object, and that the
/// arguments and environment contain no NUL.
///
/// Like Nix, pass any other literal store path through as text. Nix makes
/// only the inputs available, and a path without string context is not one.
/// Such a path is never mounted, and the sandbox's private `/nix/store`
/// hides the host's, so it names nothing inside the build. Whatever the
/// builder creates there besides its outputs fails the build. Linux dev
/// shells run in the same sandbox and accept them too. On macOS, store
/// builds and dev shells leave them as they are while relocating the rest,
/// and Seatbelt hides the host's store. Relocated builds still refuse them,
/// as they cannot rewrite them.
pub(super) fn check_references(
    drv: &Derivation,
    allowed: impl Fn(&str) -> bool,
    sandbox_shell: bool,
) -> Result<(), BuildError> {
    if let Some(channel) = Channel::new(drv)? {
        if drv.outputs.values().any(|o| o.path == channel.src) || !allowed(&channel.src) {
            return Err(Invalid(format!(
                "archive outside the closure: {STORE}{}",
                channel.src
            )));
        }
    } else if drv.builder == "/bin/sh" {
        if !sandbox_shell {
            return Err(Unsupported(
                "builder /bin/sh requires sandbox /bin/sh".into(),
            ));
        }
    } else {
        let builder = drv.builder.strip_prefix(STORE).unwrap_or_default();
        let object = builder.split('/').next().unwrap_or_default();
        if drv.outputs.values().any(|o| o.path == object) || !allowed(object) {
            return Err(Invalid(format!(
                "builder outside the closure: {}",
                drv.builder
            )));
        }
    }
    let attrs = drv.structured_attrs.iter().flat_map(structured::strings);
    for value in drv
        .env
        .values()
        .map(String::as_str)
        .chain(drv.args.iter().map(String::as_str))
        .chain(attrs)
    {
        references(value)?;
    }
    Ok(())
}

/// A validated set of objects keyed by base name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pool {
    objects: BTreeMap<String, LocalObject>,
    /// Base names of outputs whose derivations are known to be
    /// input-addressed, whether or not the pool holds them.
    input_addressed: BTreeSet<String>,
}

impl Pool {
    pub(crate) fn new(objects: &[LocalObject]) -> Result<Self, BuildError> {
        let mut pool = Self::default();
        for object in objects {
            pool.insert(object.clone())?;
        }
        Ok(pool)
    }

    /// Record outputs of input-addressed derivations.
    pub(crate) fn add_input_addressed(&mut self, names: impl IntoIterator<Item = String>) {
        self.input_addressed.extend(names);
    }

    pub(crate) fn insert(&mut self, object: LocalObject) -> Result<(), BuildError> {
        let name = store_name(&object.store_path)?.to_owned();
        if !check_nar_hash(&object.nar_hash) {
            return Err(Invalid(format!(
                "invalid NAR hash for {}",
                object.store_path
            )));
        }
        for reference in &object.references {
            store_name(reference)?;
        }
        match self.objects.get(&name) {
            Some(old) if old != &object => Err(Invalid(format!(
                "conflicting objects for {}",
                object.store_path
            ))),
            _ => {
                self.objects.insert(name, object);
                Ok(())
            }
        }
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.objects.contains_key(name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&LocalObject> {
        self.objects.get(name)
    }

    /// The objects at `paths`.
    pub(crate) fn only<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a String>,
    ) -> Result<Self, BuildError> {
        let mut only = Self::default();
        for path in paths {
            let name = store_name(path)?;
            if let Some(object) = self.objects.get(name) {
                only.objects.insert(name.to_owned(), object.clone());
            }
            if self.input_addressed.contains(name) {
                only.input_addressed.insert(name.to_owned());
            }
        }
        Ok(only)
    }

    pub(crate) fn check_pinned(&self, pinned: &BTreeMap<String, String>) -> Result<(), BuildError> {
        for object in self.objects.values() {
            if let Some(expected) = pinned.get(&object.store_path)
                && &object.nar_hash != expected
            {
                return Err(Invalid(format!(
                    "object {} has NAR hash {}, expected {expected} from evaluation",
                    object.store_path, object.nar_hash
                )));
            }
        }
        Ok(())
    }

    /// The roots and every object they reference, transitively.
    pub(crate) fn closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, LocalObject>, BuildError> {
        let mut pending: Vec<String> = roots.into_iter().map(str::to_owned).collect();
        let mut closure = BTreeMap::new();
        let mut system_checked = false;
        while let Some(name) = pending.pop() {
            if closure.contains_key(&name) {
                continue;
            }
            let object = self
                .objects
                .get(&name)
                .ok_or_else(|| Invalid(format!("missing closure object {STORE}{name}")))?;
            // Check private trees only for objects a build will mount.
            // Unused objects in the pool are ignored. One in the system
            // store must be at its own store path.
            if object.path.as_os_str() != object.store_path.as_str()
                || !(system_checked || in_system_store(&object.path)?)
            {
                canonical(&object.path)?;
            } else {
                system_checked = true;
            }
            let meta = object.path.symlink_metadata()?;
            if !(meta.is_dir() || meta.is_file() || meta.is_symlink()) {
                return Err(Invalid(format!(
                    "expected a file, directory or symlink for {}",
                    object.store_path
                )));
            }
            pending.extend(
                object
                    .references
                    .iter()
                    .map(|r| r[STORE.len()..].to_owned()),
            );
            closure.insert(name, object.clone());
        }
        Ok(closure)
    }
}

pub(crate) fn build_cores(cores: Option<u32>) -> usize {
    match cores {
        Some(0) => std::thread::available_parallelism().map_or(1, usize::from),
        Some(n) => n as usize,
        None => 1,
    }
}

/// Shared inputs of a store-path build. Validated by the caller.
pub(crate) struct Context<'a> {
    pub builds: &'a Path,
    pub pool: &'a Pool,
    pub sandbox_paths: &'a BTreeMap<String, String>,
    /// False when the builder runs on the host without a sandbox. Its
    /// outputs then get their own recipe ID and build directory, so a
    /// sandboxed plan never reuses them.
    pub sandboxed: bool,
    /// Parallelism exposed as `NIX_BUILD_CORES` (`0` = every CPU, `None` = 1).
    /// Excluded from recipe IDs and build directories, as in Nix.
    pub cores: Option<u32>,
}

impl StorePlan {
    /// Plan an isolated build from a trusted official runtime evaluation.
    /// Bind every direct edge in `inputs` and supply the verified objects of
    /// their closures. The builder sees each object read-only at its original
    /// store path, and creates each output at its original path. The
    /// output appears under `builds`, an existing canonical private directory.
    /// No code runs during this step.
    #[cfg(feature = "runtime")]
    pub fn from_runtime(
        plan: &jdix_nix_runtime::DerivationPlan,
        builds: &Path,
        inputs: &StoreInputs,
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(
                "isolated builds require Linux Bubblewrap or macOS Seatbelt".into(),
            ));
        }
        let json = crate::runtime::document(plan)?;
        let doc: Document =
            serde_json::from_slice(&json).map_err(|error| {
                match Derivation::parse(&plan.drv_path, &plan.derivation.to_string()) {
                    Err(unsupported @ Unsupported(_)) => unsupported,
                    _ => error.into(),
                }
            })?;
        let (name, drv) = doc.derivations.into_iter().next().unwrap();
        drv.validate_store_build(&name)?;
        private_dir(builds)?;
        let pool = Pool::new(&inputs.objects)?;
        check_sandbox_paths(&inputs.sandbox_paths, &pool)?;
        let context = Context {
            builds,
            pool: &pool,
            sandbox_paths: &inputs.sandbox_paths,
            sandboxed: true,
            cores: inputs.cores,
        };
        Self::prepare(&drv, &json, &context, &inputs.bindings)
    }

    pub(super) fn prepare(
        drv: &Derivation,
        identity: &[u8],
        context: &Context<'_>,
        bindings: &BTreeMap<Input, String>,
    ) -> Result<Self, BuildError> {
        Self::prepare_with(drv, identity, context, bindings, true)
    }

    /// [Self::prepare] for a development shell's root, which is never built,
    /// so its output checks are never parsed or kept.
    pub(super) fn prepare_unbuilt(
        drv: &Derivation,
        identity: &[u8],
        context: &Context<'_>,
        bindings: &BTreeMap<Input, String>,
    ) -> Result<Self, BuildError> {
        Self::prepare_with(drv, identity, context, bindings, false)
    }

    fn prepare_with(
        drv: &Derivation,
        identity: &[u8],
        context: &Context<'_>,
        bindings: &BTreeMap<Input, String>,
        built: bool,
    ) -> Result<Self, BuildError> {
        let outputs: BTreeMap<&str, &str> = drv
            .outputs
            .iter()
            .map(|(name, output)| (name.as_str(), output.path.as_str()))
            .collect();
        let required = drv.inputs.required()?;
        if !bindings.keys().eq(required.iter()) {
            let missing = required.iter().find(|i| !bindings.contains_key(i));
            return Err(Invalid(match missing {
                Some(input) => format!("missing binding for {input:?}"),
                None => "binding for an undeclared input".into(),
            }));
        }
        let mut inputs = Vec::new();
        for (input, path) in bindings {
            let name = store_name(path)?;
            if matches!(input, Input::Source(src) if src != name) {
                return Err(Invalid(format!("invalid binding for {input:?}")));
            }
            inputs.push(name);
        }
        let channel = Channel::new(drv)?;
        // Without a builder, nothing sees these.
        let no_paths = BTreeMap::new();
        let paths = match channel {
            Some(_) => &no_paths,
            None => context.sandbox_paths,
        };
        let mut roots = inputs.clone();
        for source in paths.values() {
            roots.push(mounts::split_source(source)?.0);
        }
        let closure = context.pool.closure(roots)?;
        if let Some(out) = outputs.values().find(|out| closure.contains_key(**out)) {
            return Err(Invalid(format!("output {STORE}{out} is also an input")));
        }
        check_references(
            drv,
            |name| outputs.values().any(|out| *out == name) || closure.contains_key(name),
            !context.sandboxed || paths.contains_key("/bin/sh"),
        )?;
        let mut sandbox_paths = Vec::new();
        for (target, source) in paths {
            sandbox_paths.push((target.clone(), mounts::resolve(source, &closure)?));
        }

        let identities: Vec<_> = closure
            .values()
            .map(|o| (&o.store_path, &o.nar_hash))
            .collect();
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(
            POLICY,
            &identities,
            bindings.iter().collect::<Vec<_>>(),
            paths,
        ))?);
        hash.update(identity);
        if channel.is_some() {
            hash.update(channel::POLICY);
        } else if !context.sandboxed {
            hash.update(b"\0mise-pkg-nix-build-unsandboxed-v1");
        }
        let id = hex::encode(hash.finalize());
        // The directory also names the private trees the builder sees. Two
        // copies of an object with the same NAR hash, such as a raw tree and
        // the jdix-store layout with relative dependency links, can look
        // different to a builder, so each set of mounts builds on its own.
        let mounts: Vec<_> = closure.iter().map(|(n, o)| (n, &o.path)).collect();
        let place = Sha256::digest(serde_json::to_vec(&(
            "mise-pkg-nix-build-mounts-v1",
            &id,
            mounts,
            &sandbox_paths,
        ))?);

        let cores = build_cores(context.cores).to_string();
        // Nix's order: defaults, the derivation, then forced build variables.
        let mut env: BTreeMap<String, String> = [
            ("PATH", "/path-not-set"),
            ("HOME", "/homeless-shelter"),
            ("NIX_STORE", "/nix/store"),
            ("NIX_BUILD_CORES", cores.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let owned: BTreeMap<String, String> = outputs
            .iter()
            .map(|(name, path)| ((*name).to_owned(), (*path).to_owned()))
            .collect();
        let checks = if built {
            drv.output_checks(&outputs)?
        } else {
            BTreeMap::new()
        };
        let placeholders = Placeholders::new(&owned);
        let Variables {
            env: own,
            files: mut build_files,
            mut build_paths,
        } = Variables::new(drv, &owned, &placeholders, built)?;
        env.extend(own);
        let known = &context.pool.input_addressed;
        let derived: BTreeSet<String> = closure
            .keys()
            .filter(|name| known.contains(*name))
            .cloned()
            .collect();
        let mut structured_graphs = None;
        if let Some(attrs) = &drv.structured_attrs {
            let graphs = references::parse_structured(attrs)?;
            if !graphs.is_empty() {
                references::check(&graphs, &closure, inputs)?;
                structured_graphs = Some(StructuredGraphs {
                    attrs: attrs.clone(),
                    graphs,
                    input_addressed: derived.clone(),
                });
                // Written with the graphs by `render_graphs`.
                build_files.clear();
            }
        } else if let Some(value) = drv.env.get(references::ATTRIBUTE) {
            let graphs = references::parse(value)?;
            references::check(&graphs, &closure, inputs)?;
            build_files.splice(0..0, references::files(&graphs, &closure)?);
        }
        for name in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"] {
            env.insert(name.into(), "/build".into());
            build_paths.insert(name.into());
        }
        if cfg!(target_os = "macos") && drv.pin.is_some() {
            settle_network(&mut env);
        }
        env.insert("NIX_LOG_FD".into(), "2".into());
        env.insert("TERM".into(), "xterm-256color".into());

        Ok(Self {
            directory: context.builds.join(hex::encode(place)),
            id,
            outputs: owned,
            // Nix resolves placeholders everywhere but in the program it runs.
            builder: drv.builder.clone(),
            linux32: drv.system == crate::derivation::LINUX32,
            args: drv
                .args
                .iter()
                .map(|arg| placeholders.resolve(arg))
                .collect(),
            env,
            build_files,
            graphs: structured_graphs,
            build_paths,
            checks,
            closure,
            derived,
            sandbox_paths,
            kept: BTreeSet::new(),
            kept_closure: BTreeMap::new(),
            configd: drv
                .env
                .get("__sandboxProfile")
                .is_some_and(|profile| crate::derivation::configd_profile(profile)),
            pin: drv.pin.clone(),
            host_variables: drv
                .impure_variables()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            go: super::go_builder::GoBuilder::new(&drv.name, drv),
            downloader: super::proxy::Downloader::new(drv),
            channel,
            #[cfg(target_os = "linux")]
            network: None,
        })
    }

    /// Hand the builder these structured attributes instead.
    pub(super) fn replace_attributes(&mut self, attrs: serde_json::Map<String, serde_json::Value>) {
        match &mut self.graphs {
            Some(pending) => pending.attrs = attrs,
            None => {
                self.build_files = attribute_files(&attrs, &self.outputs, serde_json::Map::new());
            }
        }
    }

    /// Write the files of structured attributes that export reference graphs.
    /// This reads every exported object, so a reused build never does it.
    pub(super) fn render_graphs(&mut self) -> Result<(), BuildError> {
        if let Some(pending) = self.graphs.take() {
            let values =
                references::values(&pending.graphs, &self.closure, &pending.input_addressed)?;
            self.build_files = attribute_files(&pending.attrs, &self.outputs, values);
        }
        Ok(())
    }

    /// Keep these already valid outputs, which `pool` holds along with
    /// their closures, instead of the builder's copies. At least one output
    /// must remain to build.
    pub(super) fn keep(&mut self, kept: BTreeSet<String>, pool: &Pool) -> Result<(), BuildError> {
        if kept.is_empty() {
            return Ok(());
        }
        if kept.len() >= self.outputs.len() {
            return Err(Invalid("every output is already valid".into()));
        }
        let mut roots = Vec::new();
        for name in &kept {
            let path = self
                .outputs
                .get(name)
                .ok_or_else(|| Invalid(format!("no output {name} to keep")))?;
            roots.push(path.as_str());
        }
        let closure = pool.closure(roots)?;
        // A kept output that needs a rebuilt one could not be valid.
        if let Some((name, _)) = self
            .outputs
            .iter()
            .find(|(name, path)| !kept.contains(*name) && closure.contains_key(*path))
        {
            return Err(Invalid(format!("a kept output refers to output {name}")));
        }
        self.kept_closure = closure;
        self.kept = kept;
        Ok(())
    }

    /// SHA-256 over the executor policy, the derivation, its bindings, sandbox
    /// paths and the NAR hashes of every mounted object. It does not depend on
    /// private locations.
    /// The build directory under `builds` is named from this ID together with
    /// the private locations of the mounted trees.
    pub fn recipe_id(&self) -> &str {
        &self.id
    }

    /// The original path of every output the builder creates, by output name.
    pub fn store_paths(&self) -> BTreeMap<String, String> {
        self.outputs
            .iter()
            .map(|(name, path)| (name.clone(), format!("{STORE}{path}")))
            .collect()
    }

    /// Where each private output will be after a successful build, by
    /// output name.
    pub fn output_paths(&self) -> BTreeMap<String, PathBuf> {
        self.outputs
            .iter()
            .map(|(name, path)| (name.clone(), self.directory.join(path)))
            .collect()
    }

    /// Run synchronously under Bubblewrap on Linux or Seatbelt on macOS. Both
    /// builder output streams go to the caller's stderr so stdout stays
    /// available for the result path. The caller must trust the plan, keep
    /// the mounted objects immutable and hold the build directory exclusively.
    /// Builders must wait for their children.
    ///
    /// macOS has no `/nix/store` without root. There the build sees a fresh
    /// copy of its closure in a private store directory exactly as long as
    /// `/nix/store`, named after its first output, such as `/tmp/y01my`,
    /// with every object's hash and name unchanged and no network. Each output is then copied to its original
    /// path with that directory replaced by `/nix/store` in its bytes and
    /// links, and changed Mach-O images signed again ad hoc. An output that
    /// names the directory by its canonical path (`/private/tmp/...`) fails.
    /// The only sandbox path supported there is `/bin/sh`, which is the
    /// host's, as in Nix's Darwin sandbox.
    ///
    /// An existing build directory is never reused or deleted. After the build,
    /// every output must be a regular file or directory. Each one's NAR is
    /// scanned for the hash parts of the mounted closure and of every output,
    /// as Nix does. Any other store path is listed in
    /// [StoreOutput::dangling]. References that make outputs refer to each
    /// other in a cycle fail the build.
    ///
    /// Outputs get the modes that Nix gives them, whatever the builder left:
    /// 0555 for directories and executable files, 0444 for other files. Remove
    /// a build directory with [jdix_relocate::remove_tree]. `remove_dir_all`
    /// and temporary directories of other crates need write permission.
    /// Returns each output by name.
    pub fn execute_trusted(self) -> Result<StoreOutputs, BuildError> {
        Ok(self.execute_built()?.outputs)
    }

    pub(crate) fn execute_built(mut self) -> Result<Built, BuildError> {
        // Until everything that a stopped build has to remove is gone.
        #[cfg(target_os = "macos")]
        let _running = darwin::stop::begin()?;
        if let Some(channel) = self.channel.take() {
            return self.reserved(|plan| plan.unpack(&channel));
        }
        check_sandbox()?;
        #[cfg(target_os = "linux")]
        if self.linux32 {
            crate::sandbox::check_linux32()?;
        }
        if let Some(builder) = &self.go {
            builder.check_inputs(&self.closure, |name| std::env::var_os(name))?;
        }
        if let Some(builder) = &self.downloader {
            builder.check(super::host_value)?;
        }
        for name in std::mem::take(&mut self.host_variables) {
            // Like the number of cores, not part of the recipe ID: whatever
            // these say, the output has to match its hash. A value of the
            // derivation's own stays if the host has none.
            if let Some(value) = super::host_value(&name) {
                super::check_impure_value(&name, &value)?;
                self.env.insert(name, value);
            }
        }
        // Like those of the host, these are not part of the recipe ID.
        if let Some(builder) = &self.go {
            for (name, value) in builder.variables(|name| std::env::var_os(name)) {
                self.env.insert((*name).into(), (*value).into());
            }
        }
        self.reserved(|plan| {
            plan.render_graphs()?;
            plan.run()
        })
    }

    /// Unpack the archive of [Self::channel] to the one output.
    fn unpack(&self, channel: &Channel) -> Result<Built, BuildError> {
        let archive = self
            .closure
            .get(&channel.src)
            .ok_or_else(|| Invalid(format!("missing archive {STORE}{}", channel.src)))?;
        for output in self.outputs.values() {
            channel.unpack(archive, &self.directory.join(output))?;
        }
        #[cfg(target_os = "macos")]
        darwin::stop::check()?;
        self.audit()
    }

    /// Fill the build directory with `build`, unless it is there already.
    fn reserved(
        mut self,
        build: impl FnOnce(&mut Self) -> Result<Built, BuildError>,
    ) -> Result<Built, BuildError> {
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = build(&mut self);
        if result.is_err() {
            // Only clean a reservation this invocation created. A cleanup
            // failure leaves the directory occupied, never a cache hit.
            let _ = remove_tree(&self.directory);
        }
        result
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn write_etc(etc: &Path) -> io::Result<()> {
        for (name, text) in [
            (
                "passwd",
                "root:x:0:0:Nix build user:/build:/noshell\n\
                 nixbld:x:1000:100:Nix build user:/build:/noshell\n\
                 nobody:x:65534:65534:Nobody:/:/noshell\n",
            ),
            ("group", "root:x:0:\nnixbld:!:100:\nnogroup:x:65534:\n"),
            ("hosts", "127.0.0.1 localhost\n::1 localhost\n"),
        ] {
            let path = etc.join(name);
            fs::write(&path, text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
        }
        Ok(())
    }

    /// What programs need to look up hosts at `servers`, for which `pasta`
    /// answers, see [crate::sandbox::name_servers].
    #[cfg(target_os = "linux")]
    fn write_network_etc(etc: &Path, servers: &[String]) -> io::Result<()> {
        let servers: String = servers
            .iter()
            .map(|server| format!("nameserver {server}\n"))
            .collect();
        for (name, text) in [
            ("resolv.conf", servers.as_str()),
            ("nsswitch.conf", "hosts: files dns\n"),
            (
                "services",
                "ssh 22/tcp\ndomain 53/tcp\ndomain 53/udp\nhttp 80/tcp\nhttps 443/tcp\n\
                 git 9418/tcp\n",
            ),
        ] {
            use std::os::unix::fs::PermissionsExt;
            let path = etc.join(name);
            fs::write(&path, text)?;
            // Whatever the umask is.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn run(&self) -> Result<Built, BuildError> {
        // The modes of Nix's sandbox. The group may write to the store, so
        // only this user can reach it.
        let private = self.directory.join("sandbox");
        create_dir(&private, 0o700)?;
        let [store, build, etc] = ["store", "build", "etc"].map(|name| private.join(name));
        for (dir, mode) in [(&store, 0o1775), (&build, 0o700), (&etc, 0o700)] {
            create_dir(dir, mode)?;
        }
        Self::write_etc(&etc)?;
        #[cfg(target_os = "linux")]
        let servers = match self.pin {
            Some(_) => crate::sandbox::name_servers()?,
            None => Vec::new(),
        };
        #[cfg(target_os = "linux")]
        if self.pin.is_some() {
            Self::write_network_etc(&etc, &servers)?;
        }
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
        }
        // The network lives as long as this holds it.
        #[cfg(target_os = "linux")]
        let (mut command, _network) = match (&self.pin, &self.network) {
            (None, _) => (self.isolate(&store, &build, &etc)?, None),
            (Some(_), Some(helper)) => {
                let (command, network) =
                    self.isolate_networked(&store, &build, &etc, helper, &servers)?;
                (command, Some(network))
            }
            (Some(_), None) => {
                return Err(Unsupported(
                    "a fixed-output builder without a network".into(),
                ));
            }
        };
        #[cfg(not(target_os = "linux"))]
        let mut command = self.isolate(&store, &build, &etc)?;
        command.stdin(std::process::Stdio::null());
        let status = log::run(
            command,
            log::display_name(self.outputs.values().map(String::as_str)),
        )?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        // The sandbox is gone and nothing below reads these directories.
        // Outputs share no files with them: they were separate mounts, which
        // hard links can't cross. Unpacked sources can take as long to delete
        // as the outputs take to check.
        let built = clean_beside(
            || {
                remove_tree(&build)?;
                remove_tree(&etc)
            },
            || self.collect(&store),
        )?;
        fs::remove_dir(private)?;
        Ok(built)
    }

    /// Move the outputs out of the private `store`, normalize and audit them.
    #[cfg(not(target_os = "macos"))]
    fn collect(&self, store: &Path) -> Result<Built, BuildError> {
        // Bubblewrap leaves an empty mount point for every bind-mounted object
        // and a symlink for every symlink-root input. Discard any stray entries
        // the builder wrote into `/nix/store` (such as `/nix/store/.links` from
        // nested Nix tools), matching Nix's ephemeral chroot `/nix/store`.
        let outputs: BTreeSet<&str> = self.outputs.values().map(String::as_str).collect();
        let mut seen_inputs = 0;
        for entry in fs::read_dir(store)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|n| outputs.contains(n)) {
                continue;
            }
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            let Some(object) = name.to_str().and_then(|n| self.closure.get(n)) else {
                remove_tree(&path)?;
                continue;
            };
            let source_is_link = object.path.symlink_metadata()?.is_symlink();
            let ok = if source_is_link {
                meta.is_symlink() && fs::read_link(&path)? == fs::read_link(&object.path)?
            } else {
                (meta.is_dir() && path.read_dir()?.next().is_none())
                    || (meta.is_file() && meta.len() == 0)
            };
            if !ok {
                return Err(BuildError::Output(path));
            }
            seen_inputs += 1;
            if meta.is_dir() {
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
        if seen_inputs != self.closure.len() {
            return Err(BuildError::Output(store.to_owned()));
        }
        for output in &outputs {
            let path = self.directory.join(output);
            let built = store.join(output);
            if !crate::output::exists(&built)? {
                return Err(BuildError::Output(path));
            }
            // The sandbox and everything in it are gone.
            #[cfg(target_os = "linux")]
            crate::output::open_up(&built)?;
            fs::rename(&built, &path)?;
            crate::output::canonicalize(&path)?;
        }
        fs::remove_dir(store)?;
        self.audit()
    }
}

/// Create a directory with exactly `mode`, whatever the umask is.
#[cfg(not(target_os = "macos"))]
fn create_dir(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().mode(0o700).create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::create_dir(path)
    }
}

/// Run `work` while `clean` runs on another thread, and return only once both
/// have finished. A failed cleanup is the error, even if `work` failed too.
#[cfg(not(target_os = "macos"))]
fn clean_beside<T>(
    clean: impl Fn() -> io::Result<()> + Sync,
    work: impl FnOnce() -> Result<T, BuildError>,
) -> Result<T, BuildError> {
    std::thread::scope(|scope| {
        let cleaning = std::thread::Builder::new()
            .name("jdix-clean".into())
            .spawn_scoped(scope, &clean);
        let Ok(cleaning) = cleaning else {
            // Without another thread, one after the other still works.
            clean()?;
            return work();
        };
        let result = work();
        match cleaning.join() {
            Ok(cleaned) => cleaned?,
            Err(panic) => std::panic::resume_unwind(panic),
        }
        result
    })
}

#[cfg(unix)]
impl StoreOutput {
    /// Relocate the output and its runtime closure into a private prefix with
    /// `jdix_relocate`, as for cached objects. `output` and `prefix` follow
    /// [jdix_relocate::relocate]. The first object in the report is this
    /// output. Publish only after success.
    pub fn relocate(
        &self,
        output: &Path,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        relocate_objects(&self.runtime_closure, output, prefix)
    }
}

/// Relocate verified objects from their own trees, in the given order.
#[cfg(unix)]
pub(crate) fn relocate_objects(
    objects: &[LocalObject],
    output: &Path,
    prefix: &Path,
) -> Result<jdix_relocate::Report, BuildError> {
    let trees = relocation_trees(objects);
    Ok(jdix_relocate::relocate_trees(&trees, output, prefix)?)
}

/// Those of `signed` whose whole closure is among them, for a private directory `dir`
/// where several prefixes use them.
#[cfg(unix)]
pub(crate) fn shared_objects<'a>(
    dir: &Path,
    signed: impl Iterator<Item = &'a LocalObject>,
) -> Result<jdix_relocate::SharedObjects, BuildError> {
    let objects = with_signed_closure(signed)?;
    Ok(jdix_relocate::SharedObjects::new(dir, objects)?)
}

/// Those of `signed` whose whole closure is among them.
#[cfg(unix)]
pub(crate) fn with_signed_closure<'a>(
    signed: impl Iterator<Item = &'a LocalObject>,
) -> Result<Vec<jdix_relocate::SharedObject>, BuildError> {
    let mut wanted: BTreeMap<_, _> = signed
        .map(|object| (object.store_path.as_str(), object))
        .collect();
    loop {
        let known: BTreeSet<_> = wanted.keys().copied().collect();
        wanted.retain(|_, object| {
            (object.references.iter()).all(|path| known.contains(path.as_str()))
        });
        if wanted.len() == known.len() {
            break;
        }
    }
    if wanted.is_empty() {
        let none = "no dependency is signed";
        return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, none).into());
    }
    Ok((wanted.values())
        .map(|object| {
            let source = jdix_relocate::StoreObject {
                store_path: object.store_path.clone(),
                nar_hash: object.nar_hash.clone(),
            };
            let references = object.references.clone();
            jdix_relocate::SharedObject::new(source, object.path.clone(), references)
        })
        .collect())
}

#[cfg(unix)]
pub(crate) fn relocation_trees<'a>(
    objects: impl IntoIterator<Item = &'a LocalObject>,
) -> Vec<(jdix_relocate::StoreObject, PathBuf)> {
    objects
        .into_iter()
        .map(|object| {
            let source = jdix_relocate::StoreObject {
                store_path: object.store_path.clone(),
                nar_hash: object.nar_hash.clone(),
            };
            (source, object.path.clone())
        })
        .collect()
}

/// Remove a tree even if the builder left read-only directories in it.
/// However deep the builder nested it, the walk holds one directory open,
/// and it never follows a link. A missing tree is not an error.
#[cfg(unix)]
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    jdix_relocate::remove_tree(path)
}

/// Remove a tree even if the builder left read-only directories in it.
#[cfg(not(unix))]
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mut pending = vec![path.to_path_buf()];
            while let Some(dir) = pending.pop() {
                if !dir.symlink_metadata()?.is_dir() {
                    continue;
                }
                let mut permissions = fs::metadata(&dir)?.permissions();
                permissions.set_readonly(false);
                fs::set_permissions(&dir, permissions)?;
                for entry in fs::read_dir(&dir)? {
                    pending.push(entry?.path());
                }
            }
            fs::remove_dir_all(path)
        }
        result => result,
    }
}

/// The options in the value of `JAVA_TOOL_OPTIONS`: separated by white space,
/// except within single or double quotes, which are not part of them.
fn java_options(value: &str) -> Vec<String> {
    let mut options = vec![String::new()];
    let mut quote = None;
    for char in value.chars() {
        match quote {
            Some(end) if char == end => quote = None,
            None if matches!(char, '"' | '\'') => quote = Some(char),
            None if char.is_ascii_whitespace() => options.push(String::new()),
            _ => options.last_mut().unwrap().push(char),
        }
    }
    options
}

/// Settings for the builder of a fixed output in the macOS sandbox, which only
/// gives it IPv4 connections to other hosts. The derivation's own values win.
fn settle_network(env: &mut BTreeMap<String, String>) {
    // Mix takes its lock with a socket on the loopback interface, which a
    // macOS sandbox can't have to itself. Nothing else uses this build's
    // directories, so it needs no lock.
    env.entry("MIX_OS_CONCURRENCY_LOCK".into())
        .or_insert_with(|| "0".into());
    // Java and .NET use IPv6 sockets for IPv4 connections too, unless told
    // not to.
    env.entry("DOTNET_SYSTEM_NET_DISABLEIPV6".into())
        .or_insert_with(|| "1".into());
    let java = env.entry("JAVA_TOOL_OPTIONS".into()).or_default();
    let chosen = java_options(java).iter().any(|option| {
        option
            .strip_prefix("-Djava.net.preferIPv4Stack")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    });
    if !chosen {
        if !java.is_empty() {
            java.push(' ');
        }
        java.push_str("-Djava.net.preferIPv4Stack=true");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivation_references_overlap_the_store_directory() {
        let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
        fn found(value: &str) -> Vec<String> {
            references(value)
                .unwrap()
                .into_iter()
                .map(|(_, name)| name.to_owned())
                .collect()
        }
        assert_eq!(found(&format!("/nix/store/nix/store/{name}/bin")), [name]);
        assert_eq!(found(&format!("/nix/store/x/nix/store/{name}")), [name]);
        assert_eq!(
            found(&format!("{STORE}{name}:{STORE}{name}/bin")),
            [name, name]
        );
        // A bare store directory or scrubbed hash is not a reference.
        assert!(found("/nix/store/ /nix/store/eeeeeeee-x /nix/store/").is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn scratch_cleanup_removes_deep_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        // Deeper than the descriptors a process may hold: macOS shells
        // start with a soft limit of 256.
        if !crate::test_support::with_descriptor_limit(64) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("build");
        let mut dirs = vec![top.clone()];
        for _ in 0..300 {
            dirs.push(dirs.last().unwrap().join("d"));
        }
        fs::create_dir_all(dirs.last().unwrap()).unwrap();
        fs::write(dirs.last().unwrap().join("f"), "").unwrap();
        for dir in dirs.iter().rev() {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        remove_tree(&top).unwrap();
        assert!(!top.exists());
    }

    #[test]
    fn scratch_cleanup_removes_wide_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        // More directories than a process may usually hold open at once.
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("build");
        fs::create_dir(&top).unwrap();
        for i in 0..3000 {
            let dir = top.join(i.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("f"), "").unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        fs::set_permissions(&top, fs::Permissions::from_mode(0o555)).unwrap();
        remove_tree(&top).unwrap();
        assert!(!top.exists());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn scratch_cleanup_overlaps_the_work_and_ends_first() {
        use std::sync::mpsc;
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("build");
        fs::create_dir(&build).unwrap();
        fs::write(build.join("f"), "").unwrap();
        // Each side waits for the other, so neither can run first alone.
        let (cleaning, started) = mpsc::channel();
        let (working, work_started) = mpsc::channel();
        let work_started = std::sync::Mutex::new(work_started);
        let wait = Duration::from_secs(20);
        let clean = || {
            cleaning.send(()).unwrap();
            work_started
                .lock()
                .unwrap()
                .recv_timeout(wait)
                .map_err(io::Error::other)?;
            // Still deleting when the work is done.
            std::thread::sleep(Duration::from_millis(50));
            remove_tree(&build)
        };
        let result = clean_beside(clean, || {
            started.recv_timeout(wait).map_err(io::Error::other)?;
            assert!(build.exists());
            working.send(()).unwrap();
            Ok(42)
        });
        assert_eq!(result.unwrap(), 42);
        assert!(!build.exists());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_failed_scratch_cleanup_fails_the_build() {
        let tmp = tempfile::tempdir().unwrap();
        // Fails for every user, root included: its parent is a file.
        let file = tmp.path().join("file");
        fs::write(&file, "").unwrap();
        let stuck = file.join("build");
        let expected = remove_tree(&stuck).unwrap_err().kind();
        let fails = |result: Result<(), BuildError>| matches!(result, Err(BuildError::Io(e)) if e.kind() == expected);
        assert!(fails(clean_beside(|| remove_tree(&stuck), || Ok(()))));
        // The cleanup's error comes first, as when it ran first.
        let output = || Err(BuildError::Output(file.clone()));
        assert!(fails(clean_beside(|| remove_tree(&stuck), output)));
        // Work that fails still waits for the cleanup and keeps its own error.
        let build = tmp.path().join("build");
        fs::create_dir(&build).unwrap();
        let clean = || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            remove_tree(&build)
        };
        assert!(matches!(
            clean_beside(clean, output),
            Err(BuildError::Output(path)) if path == file
        ));
        assert!(!build.exists());
    }

    #[test]
    fn programs_are_told_to_use_ipv4() {
        let settled = |name: &str, value: Option<&str>| {
            let mut env = BTreeMap::new();
            env.extend(value.map(|value| (name.to_owned(), value.to_owned())));
            settle_network(&mut env);
            env.remove(name).unwrap()
        };
        let ipv4 = "-Djava.net.preferIPv4Stack=true";
        for (given, expected) in [
            (None, ipv4.to_owned()),
            (Some(""), ipv4.to_owned()),
            (Some("-Xmx1g"), format!("-Xmx1g {ipv4}")),
        ] {
            assert_eq!(settled("JAVA_TOOL_OPTIONS", given), expected);
        }
        for own in [
            "-Djava.net.preferIPv4Stack=false",
            "-Xmx1g\t-Djava.net.preferIPv4Stack",
            "'-Djava.net.preferIPv4Stack=true' -Xmx1g",
            "-Djava.net.\"preferIPv4Stack\"=false",
        ] {
            assert_eq!(settled("JAVA_TOOL_OPTIONS", Some(own)), own);
        }
        for other in [
            "-Djava.net.preferIPv4StackSize=1",
            "-Dmy.java.net.preferIPv4Stack=true",
            "-Dnote='uses -Djava.net.preferIPv4Stack=true'",
        ] {
            let expected = format!("{other} {ipv4}");
            assert_eq!(settled("JAVA_TOOL_OPTIONS", Some(other)), expected);
        }
        for name in ["DOTNET_SYSTEM_NET_DISABLEIPV6", "MIX_OS_CONCURRENCY_LOCK"] {
            assert!(settled(name, None).len() == 1);
            assert_eq!(settled(name, Some("own")), "own");
        }
    }

    #[test]
    fn nix32_matches_nix() {
        // `nix hash convert --to nix32` of the SHA-256 of the empty string.
        assert_eq!(
            nix32(&Sha256::digest(b"").into()),
            "sha256:0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        );
        assert!(check_nar_hash(&nix32(&[0xff; 32])));
    }
}
