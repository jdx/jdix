//! Builds that see verified, unrelocated inputs at their original store paths.

use super::structured::{self, OutputChecks};
use super::{Derivation, Document, STORE, check_name, name_byte};
use crate::{BuildError, Input, check_sandbox, output};
use BuildError::{Invalid, Unsupported};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

// v2: placeholders resolve to the output path, and structured attributes
// reach the builder through files. v3: every output of a derivation.
const POLICY: &str = "mise-pkg-nix-build-store-v3";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// Sandbox locations that the executor provides itself.
const RESERVED: [&str; 5] = ["/nix", "/build", "/proc", "/dev", "/etc"];

/// A verified, unrelocated Nix store object in a private directory, such as an
/// object installed by `mise_pkg_store::Client::install_verbatim`. Builds
/// mount it read-only at its original store path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalObject {
    /// Original absolute store path, `/nix/store/<hash>-<name>`.
    pub store_path: String,
    /// SHA-256 of the object's NAR in Nix's `sha256:<base32>` format. It is
    /// the object's identity in recipe IDs and relocation aliases.
    pub nar_hash: String,
    /// Canonical private path of the object root: a directory, or a regular
    /// file for a file object. mise-pkg-store installs both at
    /// `<store>/<hash>-<name>`.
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
}

/// One isolated Linux build with its inputs at their original store paths.
#[derive(Debug)]
// Only the Bubblewrap launcher reads the build command and mounts.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub struct StorePlan {
    pub(crate) id: String,
    pub(crate) directory: PathBuf,
    /// Every output name and its store base name.
    pub(crate) outputs: BTreeMap<String, String>,
    pub(crate) builder: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    /// Structured attributes or ordinary `passAsFile` values, relative to /build.
    pub(crate) build_files: Vec<(String, String)>,
    /// `outputChecks` of structured attributes, by output name.
    pub(crate) checks: BTreeMap<String, OutputChecks>,
    /// Mounted objects by base name, closed under references.
    pub(crate) closure: BTreeMap<String, LocalObject>,
    /// Sandbox path and the resolved private source.
    pub(crate) sandbox_paths: Vec<(String, PathBuf)>,
    /// Outputs that are already valid, such as a cached `dev` of a
    /// derivation whose `out` is missing. The builder still creates them,
    /// but like Nix, the result keeps the existing objects. Their closures,
    /// by base name, are never mounted.
    pub(crate) kept: BTreeSet<String>,
    pub(crate) kept_closure: BTreeMap<String, LocalObject>,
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

fn check_nar_hash(hash: &str) -> bool {
    hash.strip_prefix("sha256:").is_some_and(|nix32| {
        nix32.len() == 52
            && nix32.as_bytes()[0] <= b'1'
            && nix32.bytes().all(|b| NIX32.contains(&b))
    })
}

/// Nix base32 of a digest, most significant digit first.
pub(crate) fn nix32(bytes: &[u8; 32]) -> String {
    let mut result = String::from("sha256:");
    for bit in (0..bytes.len() * 8).step_by(5).rev() {
        let byte = bit / 8;
        let pair = u16::from_le_bytes([bytes[byte], bytes.get(byte + 1).copied().unwrap_or(0)]);
        result.push(NIX32[((pair >> (bit % 8)) & 31) as usize] as char);
    }
    result
}

/// `builtins.placeholder output`: a slash and the Nix base-32 SHA-256 of
/// `nix-output:<output>`. Input-addressed derivations keep it, and Nix
/// replaces it with the output path when the build starts.
pub(crate) fn placeholder(output: &str) -> String {
    let hash = nix32(&Sha256::digest(format!("nix-output:{output}")).into());
    format!("/{}", &hash["sha256:".len()..])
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

/// Check that every literal store reference in the builder, arguments and
/// environment is allowed. The builder must start inside a mounted object.
pub(super) fn check_references(
    drv: &Derivation,
    allowed: impl Fn(&str) -> bool,
) -> Result<(), BuildError> {
    let builder = drv.builder.strip_prefix(STORE).unwrap_or_default();
    let object = builder.split('/').next().unwrap_or_default();
    if drv.outputs.values().any(|o| o.path == object) || !allowed(object) {
        return Err(Invalid(format!(
            "builder outside the closure: {}",
            drv.builder
        )));
    }
    let attrs = drv.structured_attrs.iter().flat_map(structured::strings);
    for value in drv
        .env
        .values()
        .map(String::as_str)
        .chain(drv.args.iter().map(String::as_str))
        .chain(attrs)
    {
        if let Some((_, name)) = references(value)?
            .into_iter()
            .find(|(_, name)| !allowed(name))
        {
            return Err(Invalid(format!("unbound {STORE}{name}")));
        }
    }
    Ok(())
}

/// A validated set of objects keyed by base name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pool(BTreeMap<String, LocalObject>);

impl Pool {
    pub(crate) fn new(objects: &[LocalObject]) -> Result<Self, BuildError> {
        let mut pool = Self::default();
        for object in objects {
            pool.insert(object.clone())?;
        }
        Ok(pool)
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
        match self.0.get(&name) {
            Some(old) if old != &object => Err(Invalid(format!(
                "conflicting objects for {}",
                object.store_path
            ))),
            _ => {
                self.0.insert(name, object);
                Ok(())
            }
        }
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&LocalObject> {
        self.0.get(name)
    }

    /// The roots and every object they reference, transitively.
    pub(crate) fn closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, LocalObject>, BuildError> {
        let mut pending: Vec<String> = roots.into_iter().map(str::to_owned).collect();
        let mut closure = BTreeMap::new();
        while let Some(name) = pending.pop() {
            if closure.contains_key(&name) {
                continue;
            }
            let object = self
                .0
                .get(&name)
                .ok_or_else(|| Invalid(format!("missing closure object {STORE}{name}")))?;
            // Check private trees only for objects a build will mount.
            // Unused objects in the pool are ignored.
            canonical(&object.path)?;
            let meta = object.path.symlink_metadata()?;
            if !(meta.is_dir() || meta.is_file()) {
                return Err(Invalid(format!(
                    "expected a file or directory for {}",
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

/// Check sandbox paths against the reserved locations and each other.
pub(crate) fn check_sandbox_paths(
    paths: &BTreeMap<String, String>,
    pool: &Pool,
) -> Result<(), BuildError> {
    for (target, source) in paths {
        let path = Path::new(target);
        let mut components = path.components();
        if components.next() != Some(Component::RootDir)
            || !components.all(|c| matches!(c, Component::Normal(_)))
            || target.ends_with('/')
            || path == Path::new("/")
            || RESERVED
                .iter()
                .any(|r| path.starts_with(r) || Path::new(r).starts_with(path))
            || paths
                .keys()
                .any(|other| other != target && Path::new(other).starts_with(path))
        {
            return Err(Invalid(format!("unsupported sandbox path {target}")));
        }
        let (name, _) = split_source(source)?;
        if !pool.contains(name) {
            return Err(Invalid(format!("missing sandbox path source {source}")));
        }
    }
    Ok(())
}

fn split_source(source: &str) -> Result<(&str, &str), BuildError> {
    let rest = source.strip_prefix(STORE).unwrap_or_default();
    let (name, suffix) = rest.split_once('/').unwrap_or((rest, ""));
    check_name(name)?;
    if !suffix.is_empty() && suffix.split('/').any(|c| matches!(c, "" | "." | "..")) {
        return Err(Invalid(format!("unsupported sandbox path source {source}")));
    }
    Ok((name, suffix))
}

/// The rest of an absolute link target below `/nix/store`, matched by
/// components as the kernel does, so `/nix//store/` and `/./nix/store/` count.
/// The rest keeps its own syntax for the resolver to check.
fn store_relative(target: &str) -> Option<&str> {
    let mut rest = target.strip_prefix('/')?;
    for expected in ["nix", "store"] {
        loop {
            if rest.is_empty() {
                return None;
            }
            let (part, tail) = rest.split_once('/').unwrap_or((rest, ""));
            rest = tail;
            match part {
                "" | "." => {}
                _ if part == expected => break,
                _ => return None,
            }
        }
    }
    Some(rest)
}

/// Follow a store path to its private file or directory as the builder would
/// see it: absolute links through `/nix/store` and relative links between
/// objects stay inside the mounted closure. Anything else is rejected.
fn resolve(source: &str, closure: &BTreeMap<String, LocalObject>) -> Result<PathBuf, BuildError> {
    let fail = || Invalid(format!("unresolvable sandbox path source {source}"));
    let host = |logical: &[String]| {
        let mut path = closure[&logical[0]].path.clone();
        path.extend(&logical[1..]);
        path
    };
    let mut pending: Vec<String> = source[STORE.len()..]
        .rsplit('/')
        .map(str::to_owned)
        .collect();
    let mut logical: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        // As in the kernel, any further component, even `.`, `..` or an
        // empty one, requires the path so far to be a directory. Symlinks
        // never remain in `logical`.
        if !logical.is_empty()
            && !host(&logical)
                .symlink_metadata()
                .map_err(|_| fail())?
                .is_dir()
        {
            return Err(fail());
        }
        match part.as_str() {
            "" | "." => {}
            ".." => {
                logical.pop().ok_or_else(fail)?;
            }
            _ if logical.is_empty() => {
                if !closure.contains_key(&part) {
                    return Err(fail());
                }
                logical.push(part);
            }
            _ => {
                logical.push(part);
                let path = host(&logical);
                if !path.symlink_metadata().map_err(|_| fail())?.is_symlink() {
                    continue;
                }
                links += 1;
                let target = fs::read_link(&path)?;
                let target = target.to_str().filter(|_| links <= 40).ok_or_else(fail)?;
                logical.pop();
                let relative = if let Some(rest) = store_relative(target) {
                    logical.clear();
                    rest
                } else if target.starts_with('/') {
                    return Err(fail());
                } else {
                    target
                };
                pending.extend(relative.rsplit('/').map(str::to_owned));
            }
        }
    }
    if logical.is_empty() {
        return Err(fail());
    }
    let path = host(&logical);
    let meta = path.symlink_metadata()?;
    if !(meta.is_file() || meta.is_dir()) {
        return Err(fail());
    }
    Ok(path)
}

/// Shared inputs of a store-path build. Validated by the caller.
pub(crate) struct Context<'a> {
    pub builds: &'a Path,
    pub pool: &'a Pool,
    pub sandbox_paths: &'a BTreeMap<String, String>,
}

impl StorePlan {
    /// Plan an isolated Linux build from a trusted official runtime evaluation.
    /// Bind every direct edge in `inputs` and supply the verified objects of
    /// their closures. The builder sees each object read-only at its original
    /// store path, and creates each output at its original path. The
    /// output appears under `builds`, an existing canonical private directory.
    /// No code runs during this step.
    pub fn from_runtime(
        plan: &mise_pkg_nix_runtime::DerivationPlan,
        builds: &Path,
        inputs: &StoreInputs,
    ) -> Result<Self, BuildError> {
        if !cfg!(target_os = "linux") {
            return Err(Unsupported(
                "isolated builds require Linux Bubblewrap".into(),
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
        };
        Self::prepare(&drv, &json, &context, &inputs.bindings)
    }

    pub(super) fn prepare(
        drv: &Derivation,
        identity: &[u8],
        context: &Context<'_>,
        bindings: &BTreeMap<Input, String>,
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
        let mut roots = Vec::new();
        for (input, path) in bindings {
            let name = store_name(path)?;
            if matches!(input, Input::Source(src) if src != name) {
                return Err(Invalid(format!("invalid binding for {input:?}")));
            }
            roots.push(name);
        }
        for source in context.sandbox_paths.values() {
            roots.push(split_source(source)?.0);
        }
        let closure = context.pool.closure(roots)?;
        if let Some(out) = outputs.values().find(|out| closure.contains_key(**out)) {
            return Err(Invalid(format!("output {STORE}{out} is also an input")));
        }
        check_references(drv, |name| {
            outputs.values().any(|out| *out == name) || closure.contains_key(name)
        })?;
        let mut sandbox_paths = Vec::new();
        for (target, source) in context.sandbox_paths {
            sandbox_paths.push((target.clone(), resolve(source, &closure)?));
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
            context.sandbox_paths,
        ))?);
        hash.update(identity);
        let id = hex::encode(hash.finalize());
        // The directory also names the private trees the builder sees. Two
        // copies of an object with the same NAR hash, such as a raw tree and
        // the mise-pkg-store layout with relative dependency links, can look
        // different to a builder, so each set of mounts builds on its own.
        let mounts: Vec<_> = closure.iter().map(|(n, o)| (n, &o.path)).collect();
        let place = Sha256::digest(serde_json::to_vec(&(
            "mise-pkg-nix-build-mounts-v1",
            &id,
            mounts,
            &sandbox_paths,
        ))?);

        // Nix's order: defaults, the derivation, then forced build variables.
        let mut env: BTreeMap<String, String> = [
            ("PATH", "/path-not-set"),
            ("HOME", "/homeless-shelter"),
            ("NIX_STORE", "/nix/store"),
            ("NIX_BUILD_CORES", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        // Nix resolves each output's placeholder in everything the builder
        // sees, but the recipe identity keeps the derivation as written.
        let placeholders: Vec<_> = outputs
            .iter()
            .map(|(name, path)| (placeholder(name), format!("{STORE}{path}")))
            .collect();
        let resolve = |s: &str| {
            let mut s = s.to_owned();
            for (placeholder, path) in &placeholders {
                if s.contains(placeholder.as_str()) {
                    s = s.replace(placeholder.as_str(), path);
                }
            }
            s
        };
        let owned: BTreeMap<String, String> = outputs
            .iter()
            .map(|(name, path)| ((*name).to_owned(), (*path).to_owned()))
            .collect();
        // Structured attributes reach the builder only through the two files.
        let mut build_files = Vec::new();
        let checks = drv.output_checks(&outputs)?;
        match &drv.structured_attrs {
            Some(attrs) => {
                // Like Nix, render first and rewrite the text, so keys
                // keep the order of the attributes as written.
                let (json, sh) = structured::files(attrs, &owned);
                for (name, file, text) in [
                    ("NIX_ATTRS_JSON_FILE", structured::JSON_FILE, json),
                    ("NIX_ATTRS_SH_FILE", structured::SH_FILE, sh),
                ] {
                    env.insert(name.into(), format!("/build/{file}"));
                    build_files.push((file.into(), resolve(&text)));
                }
            }
            None => {
                let names: BTreeSet<_> = drv
                    .env
                    .get("passAsFile")
                    .into_iter()
                    .flat_map(|s| s.split([' ', '\t', '\n', '\r']))
                    .filter(|name| !name.is_empty())
                    .collect();
                for (key, value) in &drv.env {
                    if names.contains(key.as_str()) {
                        // Only the name digest reaches the filesystem. A later
                        // explicit fooPath shadows the generated variable.
                        let hash = nix32(&Sha256::digest(key.as_bytes()).into());
                        let file = format!(".attr-{}", &hash["sha256:".len()..]);
                        env.insert(format!("{key}Path"), format!("/build/{file}"));
                        build_files.push((file, resolve(value)));
                    } else {
                        env.insert(key.clone(), resolve(value));
                    }
                }
            }
        }
        for name in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"] {
            env.insert(name.into(), "/build".into());
        }
        env.insert("NIX_LOG_FD".into(), "2".into());
        env.insert("TERM".into(), "xterm-256color".into());

        Ok(Self {
            directory: context.builds.join(hex::encode(place)),
            id,
            outputs: owned,
            builder: drv.builder.clone(),
            args: drv.args.iter().map(|a| resolve(a)).collect(),
            env,
            build_files,
            checks,
            closure,
            sandbox_paths,
            kept: BTreeSet::new(),
            kept_closure: BTreeMap::new(),
        })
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

    /// Run synchronously under Bubblewrap. Both builder output streams go to
    /// the caller's stderr so stdout stays available for the result path.
    /// The caller must trust the plan, keep the mounted objects immutable and hold
    /// the build directory exclusively. Builders must wait for their children.
    ///
    /// An existing build directory is never reused or deleted. After the build,
    /// every output must be a regular file or directory. Each one's NAR is
    /// scanned for the hash parts of the mounted closure and of every output,
    /// as Nix does. Any other complete store reference fails the build, and
    /// so do references that make outputs refer to each other in a cycle.
    /// Returns each output by name.
    pub fn execute_trusted(self) -> Result<StoreOutputs, BuildError> {
        Ok(self.execute_built()?.outputs)
    }

    pub(crate) fn execute_built(self) -> Result<Built, BuildError> {
        check_sandbox()?;
        match fs::create_dir(&self.directory) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(BuildError::Occupied(self.directory));
            }
            result => result?,
        }
        let result = self.run();
        if result.is_err() {
            // Only clean a reservation this invocation created. A cleanup
            // failure leaves the directory occupied, never a cache hit.
            let _ = remove_tree(&self.directory);
        }
        result
    }

    pub(super) fn write_etc(etc: &Path) -> io::Result<()> {
        fs::write(
            etc.join("passwd"),
            "root:x:0:0:Nix build user:/build:/noshell\n\
             nixbld:x:1000:100:Nix build user:/build:/noshell\n\
             nobody:x:65534:65534:Nobody:/:/noshell\n",
        )?;
        fs::write(
            etc.join("group"),
            "root:x:0:\nnixbld:!:100:\nnogroup:x:65534:\n",
        )?;
        fs::write(etc.join("hosts"), "127.0.0.1 localhost\n::1 localhost\n")
    }

    fn run(&self) -> Result<Built, BuildError> {
        let store = self.directory.join("store");
        let build = self.directory.join("build");
        let etc = self.directory.join("etc");
        for dir in [&store, &build, &etc] {
            fs::create_dir(dir)?;
        }
        Self::write_etc(&etc)?;
        for (file, text) in &self.build_files {
            let path = build.join(file);
            fs::write(&path, text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
        }
        let status = self
            .isolate(&store, &build, &etc)?
            .stdin(std::process::Stdio::null())
            .stdout(io::stderr())
            .status()
            .map_err(crate::SandboxError::Launch)?;
        if !status.success() {
            return Err(BuildError::Failed(status));
        }
        remove_tree(&build)?;
        remove_tree(&etc)?;
        // Bubblewrap leaves an empty mount point for every mounted object.
        // Anything else besides the outputs was written by the builder.
        let outputs: BTreeSet<&str> = self.outputs.values().map(String::as_str).collect();
        for entry in fs::read_dir(&store)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(|n| outputs.contains(n)) {
                continue;
            }
            let path = entry.path();
            let meta = path.symlink_metadata()?;
            let empty = (meta.is_dir() && path.read_dir()?.next().is_none())
                || (meta.is_file() && meta.len() == 0);
            if !(empty && name.to_str().is_some_and(|n| self.closure.contains_key(n))) {
                return Err(BuildError::Output(path));
            }
            if meta.is_dir() {
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
        for output in &outputs {
            let path = self.directory.join(output);
            fs::rename(store.join(output), &path).map_err(|_| BuildError::Output(path.clone()))?;
            output::canonicalize(&path, 0)?;
        }
        fs::remove_dir(&store)?;
        self.audit()
    }

    /// Hash and scan every output, reject reference cycles between them,
    /// then apply the derivation's output checks.
    pub(crate) fn audit(&self) -> Result<Built, BuildError> {
        let mut candidates = BTreeMap::new();
        for name in self.closure.keys().chain(self.outputs.values()) {
            candidates.insert(hash_part(name), format!("{STORE}{name}"));
        }
        let mut audits = BTreeMap::new();
        for (name, path) in &self.outputs {
            // Like Nix, every output must exist, even one already valid.
            let path = self.directory.join(path);
            if path.symlink_metadata().is_err() {
                return Err(BuildError::Output(path));
            }
            let audit = output::audit_store(&path, &candidates)?;
            audits.insert(name.as_str(), audit);
        }
        self.check_cycles(&audits)?;
        let nar_hashes = audits
            .iter()
            .map(|(name, audit)| ((*name).to_owned(), nix32(&audit.nar_sha256)))
            .collect();
        let objects: BTreeMap<&str, LocalObject> = audits
            .iter()
            .map(|(name, audit)| {
                let path = &self.outputs[*name];
                let object = match self.kept_closure.get(path) {
                    Some(kept) if self.kept.contains(*name) => kept.clone(),
                    _ => LocalObject {
                        store_path: format!("{STORE}{path}"),
                        nar_hash: nix32(&audit.nar_sha256),
                        path: self.directory.join(path),
                        references: audit.references.clone(),
                    },
                };
                (path.as_str(), object)
            })
            .collect();
        let mut outputs = BTreeMap::new();
        for (name, audit) in &audits {
            let path = self.outputs[*name].as_str();
            let output = self.finish(&objects, path);
            if self.kept.contains(*name) {
                // Both the rebuilt copy and the valid object kept in its
                // place must pass the output's checks.
                if let Some(checks) = self.checks.get(*name) {
                    let mut rebuilt = objects.clone();
                    rebuilt.insert(
                        path,
                        LocalObject {
                            store_path: format!("{STORE}{path}"),
                            nar_hash: nix32(&audit.nar_sha256),
                            path: self.directory.join(path),
                            references: audit.references.clone(),
                        },
                    );
                    checks.check(&self.finish(&rebuilt, path), audit.nar_size)?;
                    checks.check(&output, output::nar_size(&output.object.path)?)?;
                }
                continue;
            }
            if let Some(checks) = self.checks.get(*name) {
                checks.check(&output, audit.nar_size)?;
            }
            outputs.insert((*name).to_owned(), output);
        }
        Ok(Built {
            nar_hashes,
            outputs,
        })
    }

    /// Nix registers the outputs of one build in dependency order and fails
    /// when the outputs refer to each other in a cycle. A self-reference is
    /// fine.
    fn check_cycles(&self, audits: &BTreeMap<&str, output::Audit>) -> Result<(), BuildError> {
        let by_path: BTreeMap<String, &str> = self
            .outputs
            .iter()
            .map(|(name, path)| (format!("{STORE}{path}"), name.as_str()))
            .collect();
        let edges = |name: &str| -> Vec<&str> {
            audits[name]
                .references
                .iter()
                .filter_map(|r| by_path.get(r).copied())
                .filter(|other| *other != name)
                .collect()
        };
        // Iterative depth-first search: grey on the stack, black when done.
        let mut done = BTreeSet::new();
        for &start in audits.keys() {
            if done.contains(start) {
                continue;
            }
            let mut stack = vec![(start, edges(start), 0)];
            let mut grey = BTreeSet::from([start]);
            while let Some((name, next, index)) = stack.last_mut() {
                let Some(&child) = next.get(*index) else {
                    grey.remove(*name);
                    done.insert(*name);
                    stack.pop();
                    continue;
                };
                *index += 1;
                if grey.contains(child) {
                    return Err(BuildError::OutputCycle {
                        output: child.to_owned(),
                        from: (*name).to_owned(),
                    });
                }
                if !done.contains(child) {
                    grey.insert(child);
                    stack.push((child, edges(child), 0));
                }
            }
        }
        Ok(())
    }

    /// One output's object and runtime closure. Sibling outputs come from
    /// `objects`, the rest from the mounted or kept closures.
    fn finish(&self, objects: &BTreeMap<&str, LocalObject>, path: &str) -> StoreOutput {
        let object = objects[path].clone();
        let mut pending: Vec<_> = object
            .references
            .iter()
            .map(|r| r[STORE.len()..].to_owned())
            .collect();
        let mut seen = BTreeSet::from([path.to_owned()]);
        let mut runtime_closure = vec![object.clone()];
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            // Audited references and closure members are always mounted,
            // outputs of this build or kept.
            let dependency = objects
                .get(name.as_str())
                .or_else(|| self.closure.get(&name))
                .or_else(|| self.kept_closure.get(&name))
                .expect("audited references are known objects");
            pending.extend(
                dependency
                    .references
                    .iter()
                    .map(|r| r[STORE.len()..].to_owned()),
            );
            runtime_closure.push(dependency.clone());
        }
        StoreOutput {
            object,
            recipe_id: self.id.clone(),
            runtime_closure,
        }
    }
}

#[cfg(unix)]
impl StoreOutput {
    /// Relocate the output and its runtime closure into a private prefix with
    /// `mise_pkg_relocate`, as for cached objects. `output` and `prefix` follow
    /// [mise_pkg_relocate::relocate]. The first object in the report is this
    /// output. Publish only after success.
    pub fn relocate(
        &self,
        output: &Path,
        prefix: &Path,
    ) -> Result<mise_pkg_relocate::Report, BuildError> {
        relocate_objects(&self.runtime_closure, output, prefix)
    }
}

/// Relocate verified objects from their own trees, in the given order.
#[cfg(unix)]
pub(crate) fn relocate_objects(
    objects: &[LocalObject],
    output: &Path,
    prefix: &Path,
) -> Result<mise_pkg_relocate::Report, BuildError> {
    let trees = relocation_trees(objects);
    Ok(mise_pkg_relocate::relocate_trees(&trees, output, prefix)?)
}

#[cfg(unix)]
pub(crate) fn relocation_trees<'a>(
    objects: impl IntoIterator<Item = &'a LocalObject>,
) -> Vec<(mise_pkg_relocate::StoreObject, PathBuf)> {
    objects
        .into_iter()
        .map(|object| {
            let source = mise_pkg_relocate::StoreObject {
                store_path: object.store_path.clone(),
                nar_hash: object.nar_hash.clone(),
            };
            (source, object.path.clone())
        })
        .collect()
}

/// Remove a tree even if the builder left read-only directories in it.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path)?;
            fs::remove_dir_all(path)
        }
        result => result,
    }
}

/// Let the owner remove every directory below `path`, however deep a builder
/// nested it. Symlinks are never followed.
fn make_writable(path: &Path) -> io::Result<()> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if !dir.symlink_metadata()?.is_dir() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        for entry in fs::read_dir(&dir)? {
            pending.push(entry?.path());
        }
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn scratch_cleanup_removes_deep_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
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
    fn placeholder_matches_nix() {
        // `builtins.placeholder "out"` in official Nix 2.36.
        assert_eq!(
            placeholder("out"),
            "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9"
        );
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

    fn object(store_path: &str, path: PathBuf, references: &[&str]) -> LocalObject {
        LocalObject {
            store_path: store_path.into(),
            nar_hash: nix32(&[0; 32]),
            path,
            references: references.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    #[test]
    fn sandbox_sources_follow_store_links_inside_the_closure() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let a = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-wrapper";
        let b = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-busybox";
        fs::create_dir_all(root.join("a/bin")).unwrap();
        fs::create_dir_all(root.join("b/bin")).unwrap();
        fs::write(root.join("b/bin/busybox"), "").unwrap();
        symlink(format!("{b}/bin/busybox"), root.join("a/bin/sh")).unwrap();
        // The extracted store's relative form for a dependency link.
        symlink(
            "../bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-busybox/bin",
            root.join("a/tools"),
        )
        .unwrap();
        symlink("/etc/passwd", root.join("a/bin/host")).unwrap();
        symlink(
            "/nix/store/cccccccccccccccccccccccccccccccc-x/y",
            root.join("a/bin/other"),
        )
        .unwrap();
        let pool = Pool::new(&[
            object(a, root.join("a"), &[b]),
            object(b, root.join("b"), &[]),
            // Unused objects are never inspected.
            object(
                "/nix/store/dddddddddddddddddddddddddddddddd-gone",
                root.join("gone"),
                &[],
            ),
        ])
        .unwrap();
        let closure = pool.closure([&a[11..]]).unwrap();
        let busybox = root.join("b/bin/busybox");
        assert_eq!(resolve(&format!("{a}/bin/sh"), &closure).unwrap(), busybox);
        assert_eq!(
            resolve(&format!("{a}/tools/busybox"), &closure).unwrap(),
            busybox
        );
        assert_eq!(resolve(a, &closure).unwrap(), root.join("a"));
        // Absolute links match `/nix/store` by components, as the kernel does.
        let busybox_name = &b[11..];
        for (link, target) in [
            ("double", format!("/nix//store/{busybox_name}/bin/busybox")),
            ("dot", format!("/./nix/./store//{busybox_name}/bin/busybox")),
            ("storex", format!("/nix/storex/{busybox_name}/bin/busybox")),
            (
                "up",
                format!("/nix/../nix/store/{busybox_name}/bin/busybox"),
            ),
        ] {
            symlink(target, root.join("a/bin").join(link)).unwrap();
        }
        for link in ["double", "dot"] {
            assert_eq!(
                resolve(&format!("{a}/bin/{link}"), &closure).unwrap(),
                busybox,
                "{link}"
            );
        }
        fs::write(root.join("a/regular"), "").unwrap();
        symlink("regular/../bin", root.join("a/through-file")).unwrap();
        symlink("regular/.", root.join("a/file-dot")).unwrap();
        for source in [
            "bin/host",
            "bin/other",
            "bin/missing",
            "../..",
            "through-file/sh",
            "file-dot",
            "regular/",
            "regular/../bin/sh",
            "bin/storex",
            // `..` before the store directory is not interpreted: fail closed.
            "bin/up",
        ] {
            assert!(
                resolve(&format!("{a}/{source}"), &closure).is_err(),
                "{source}"
            );
        }
        assert!(
            pool.closure(["dddddddddddddddddddddddddddddddd-gone"])
                .is_err()
        );
        assert!(pool.closure(["eeeeeeee"]).is_err());
    }

    #[test]
    fn sandbox_paths_avoid_reserved_and_nested_locations() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap().join("sh");
        fs::write(&path, "").unwrap();
        let sh = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-sh";
        let pool = Pool::new(&[LocalObject {
            store_path: sh.into(),
            nar_hash: nix32(&[0; 32]),
            path,
            references: BTreeSet::new(),
        }])
        .unwrap();
        let check = |target: &str, source: &str| {
            check_sandbox_paths(&BTreeMap::from([(target.into(), source.into())]), &pool)
        };
        assert!(check("/bin/sh", sh).is_ok());
        assert!(check("/usr/bin/env", &format!("{sh}/bin/env")).is_ok());
        for target in [
            "/",
            "/nix/store/x",
            "/etc/passwd",
            "/etc",
            "/build",
            "bin/sh",
            "/bin/../sh",
            "/bin/",
        ] {
            assert!(check(target, sh).is_err(), "{target}");
        }
        for source in [
            "/bin/sh",
            "/nix/store/cccccccccccccccccccccccccccccccc-sh",
            &format!("{sh}/../x"),
            &format!("{sh}//x"),
        ] {
            assert!(check("/bin/sh", source).is_err(), "{source}");
        }
        let nested = BTreeMap::from([("/opt".into(), sh.into()), ("/opt/sh".into(), sh.into())]);
        assert!(check_sandbox_paths(&nested, &pool).is_err());
    }
}
