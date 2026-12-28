//! `--gpu`: Mesa for the nixpkgs programs that `run`, `x` and `dev` start.
//!
//! nixpkgs programs look for GPU drivers in `/run/opengl-driver`, which only
//! NixOS provides, and cannot load the host's drivers. This takes Mesa from
//! the same nixpkgs as the program, because a program cannot load a Mesa
//! built for a newer glibc than its own. See `docs/design/gpu-drivers.md`.
//!
//! The variables make programs load code. They are set only for a command
//! the user started with the option on, never from a project's settings.
use super::flakeref::FlakeRef;
use super::realise::{Evaluation, Purpose};
use super::source::Flake;
use super::{Context, Error, Result, dirs, strict};
use jdix_nix_build::Installable as Select;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const EGL: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
const GBM: &str = "GBM_BACKENDS_PATH";
const VULKAN: &str = "VK_ADD_DRIVER_FILES";
const DRI: &str = "LIBGL_DRIVERS_PATH";
pub const LIBRARIES: &str = "LD_LIBRARY_PATH";
const GLX_LIBRARY: &str = "libGLX_mesa.so.0";

/// What a program needs to find Mesa.
#[derive(Debug, Default, PartialEq)]
pub struct Drivers {
    /// Variables to set, none of which had a value.
    pub variables: Vec<(&'static str, OsString)>,
    /// A directory to put last in `LD_LIBRARY_PATH`. It holds only Mesa's GLX
    /// library, which no other variable can name.
    pub libraries: Option<PathBuf>,
}

impl Drivers {
    /// `LD_LIBRARY_PATH` with [Self::libraries] after `current`.
    pub fn library_path(&self, current: Option<&OsStr>) -> Option<OsString> {
        let dir = self.libraries.as_ref()?;
        let mut path = current.unwrap_or_default().to_owned();
        if !path.is_empty() {
            path.push(":");
        }
        path.push(dir);
        Some(path)
    }
}

/// Whether to supply drivers: the command's `--gpu`, or the user's setting.
/// The setting can be shared between hosts, so one that cannot use it
/// ignores it, while the flag asks for something it will not get.
pub fn wanted(ctx: &Context, flag: bool) -> Result<bool> {
    if cfg!(target_os = "linux") {
        Ok(flag || ctx.config.gpu)
    } else if flag {
        Err(Error::Unsupported("--gpu on this system".into()))
    } else {
        Ok(false)
    }
}

/// The nixpkgs a flake's programs come from.
#[derive(Debug, PartialEq)]
enum Nixpkgs {
    /// A lock whose only root input, `nixpkgs`, is that nixpkgs, and which inputs in it
    /// follow one outside of it in the project's lock.
    Locked(Value, Vec<Outside>),
    /// The local flake itself, which has no `nixpkgs` input.
    Local(FlakeRef),
}

impl Nixpkgs {
    /// Whether both have the same source, however each flake names it.
    fn same(&self, other: &Self) -> bool {
        fn hash(nixpkgs: &Nixpkgs) -> Option<&Value> {
            let Nixpkgs::Locked(lock, _) = nixpkgs else {
                return None;
            };
            let name = root_inputs(lock)?["nixpkgs"].as_str()?;
            lock["nodes"][name]["locked"].get("narHash")
        }
        match (hash(self), hash(other)) {
            (Some(a), Some(b)) => a == b,
            _ => self == other,
        }
    }
}

/// Where Mesa comes from.
pub struct Source {
    nixpkgs: Nixpkgs,
    /// Whether a local project chose it, so that strict trust covers it.
    project: bool,
}

/// [nixpkgs] of an open flake, and whose choice it is.
pub fn source(reference: &FlakeRef, flake: &Flake) -> Result<Source> {
    Ok(Source {
        nixpkgs: nixpkgs(reference, flake)?,
        project: !flake.is_remote(),
    })
}

/// The nixpkgs of an open flake: its locked input of that name, after any
/// `--override-input`, or else the flake itself.
fn nixpkgs(reference: &FlakeRef, flake: &Flake) -> Result<Nixpkgs> {
    let text = flake.snapshot.lock();
    let lock: Value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(text)?
    };
    if let Some((lock, outside)) = locked_nixpkgs(&lock)? {
        return Ok(Nixpkgs::Locked(lock, outside));
    }
    let Some(remote) = &flake.remote else {
        return Ok(Nixpkgs::Local(reference.clone()));
    };
    if root_inputs(&lock).is_some_and(|inputs| !inputs.is_empty()) {
        return Err(none_found());
    }
    let node = json!({ "locked": remote.locked, "original": remote.resolved });
    let lock = lock_of(
        "nixpkgs",
        [("nixpkgs".to_owned(), node)].into_iter().collect(),
    );
    Ok(Nixpkgs::Locked(lock, Vec::new()))
}

pub fn none_found() -> Error {
    Error::msg(
        "--gpu takes Mesa from the program's nixpkgs, but the flake has no input named 'nixpkgs'",
    )
}

fn root_inputs(lock: &Value) -> Option<&Map<String, Value>> {
    let root = lock["root"].as_str()?;
    lock["nodes"][root]["inputs"].as_object()
}

fn lock_of(nixpkgs: &str, mut nodes: Map<String, Value>) -> Value {
    // A node may already have the usual name of the root.
    let mut root = "root".to_owned();
    while nodes.contains_key(&root) {
        root.push('_');
    }
    nodes.insert(root.clone(), json!({ "inputs": { "nixpkgs": nixpkgs } }));
    super::sorted(json!({ "nodes": nodes, "root": root, "version": 7 }))
}

/// Where an input is in a lock: the inputs that lead there from the root, none of which
/// follows another, and its node.
#[derive(Clone, Debug, PartialEq)]
struct Place {
    path: Vec<String>,
    node: String,
}

/// Where this path from the root leads. `None` for a lock that does not make sense.
fn place(lock: &Value, path: &[String], depth: usize) -> Option<Place> {
    // Follows can name inputs that follow others. Real locks nest a few deep.
    let depth = depth.checked_sub(1)?;
    let mut at = Place {
        path: Vec::new(),
        node: lock["root"].as_str()?.to_owned(),
    };
    for name in path {
        let input = lock["nodes"][&at.node]["inputs"].get(name)?;
        at = match input.as_str() {
            Some(node) => Place {
                path: below(&at.path, name),
                node: node.to_owned(),
            },
            None => place(lock, &follows(input)?, depth)?,
        };
    }
    Some(at)
}

fn follows(input: &Value) -> Option<Vec<String>> {
    let names = input.as_array()?.iter();
    names.map(|name| name.as_str().map(str::to_owned)).collect()
}

fn below(path: &[String], name: &str) -> Vec<String> {
    [path, &[name.to_owned()]].concat()
}

/// An input of nixpkgs that follows one outside of it, as paths in the new lock and in
/// the project's.
type Outside = (Vec<String>, Vec<String>);

/// Copies nixpkgs and what it needs to a lock of its own.
struct Part<'a> {
    lock: &'a Value,
    nodes: Map<String, Value>,
    /// Where the flakes above the current one were, and where they are now.
    moved: Vec<(Vec<String>, Vec<String>)>,
    outside: Vec<Outside>,
}

impl Part<'_> {
    /// Copy the input at `from` and return the name of its node.
    ///
    /// The lock check wants the `follows` of each flake as it is written, so only the part
    /// of the path that leads to that flake changes. An input that follows one outside of
    /// nixpkgs gets a copy of that one's pin. The check then compares it with what its own
    /// flake declares.
    fn copy(&mut self, from: Place, to: Vec<String>) -> Result<String> {
        let invalid = || Error::msg("--gpu cannot read the input 'nixpkgs' in flake.lock");
        // The limits of the lock check. A lock beyond them could be a cycle.
        if to.len() > 64 || self.nodes.len() >= jdix_nix_eval::locked_inputs::MAX_NODES {
            return Err(invalid());
        }
        let mut found = self.lock["nodes"]
            .get(&from.node)
            .cloned()
            .ok_or_else(invalid)?;
        // A relative path means nothing outside the flake that has it.
        if found["locked"]["type"] == "path"
            && !found["locked"]["path"]
                .as_str()
                .is_some_and(|path| path.starts_with('/'))
        {
            return Err(Error::msg(
                "--gpu cannot use an input 'nixpkgs' that is a relative path",
            ));
        }
        // Each input with a pin has its own node.
        let mut name = from.node;
        while self.nodes.contains_key(&name) {
            name.push('_');
        }
        self.nodes.insert(name.clone(), Value::Null);
        self.moved.push((from.path.clone(), to.clone()));
        if let Some(inputs) = found.get_mut("inputs").and_then(Value::as_object_mut) {
            for (key, input) in inputs {
                let (from, to) = (below(&from.path, key), below(&to, key));
                if let Some(node) = input.as_str() {
                    let node = node.to_owned();
                    *input = self.copy(Place { path: from, node }, to)?.into();
                    continue;
                }
                let path = follows(input).ok_or_else(invalid)?;
                let target = place(self.lock, &path, 16).ok_or_else(invalid)?;
                if let Some(path) = self.moved(&path).or_else(|| self.moved(&target.path)) {
                    *input = path.into();
                    continue;
                }
                if target.path.is_empty() {
                    return Err(Error::msg(format!(
                        "--gpu cannot use the project's nixpkgs: '{}' follows the project itself",
                        shown(&to)
                    )));
                }
                self.outside.push((to.clone(), path));
                *input = self.copy(target, to)?.into();
            }
        }
        self.moved.pop();
        self.nodes.insert(name.clone(), found);
        Ok(name)
    }

    /// Where the input at this path is now, if it is in one of the flakes above.
    fn moved(&self, path: &[String]) -> Option<Vec<String>> {
        self.moved.iter().rev().find_map(|(from, to)| {
            let rest = path.strip_prefix(from.as_slice())?;
            Some([to, rest].concat())
        })
    }
}

fn shown(path: &[String]) -> String {
    jdix_core::printable::printable_text(&super::redact_text(&path.join("/"))).to_string()
}

/// The part of `lock` that its root input `nixpkgs` needs.
fn locked_nixpkgs(lock: &Value) -> Result<Option<(Value, Vec<Outside>)>> {
    if root_inputs(lock).is_none_or(|inputs| !inputs.contains_key("nixpkgs")) {
        return Ok(None);
    }
    let path = ["nixpkgs".to_owned()];
    let from = place(lock, &path, 16)
        .ok_or_else(|| Error::msg("--gpu cannot read the input 'nixpkgs' in flake.lock"))?;
    let mut part = Part {
        lock,
        nodes: Map::new(),
        moved: Vec::new(),
        outside: Vec::new(),
    };
    let start = part.copy(from, path.into())?;
    Ok(Some((lock_of(&start, part.nodes), part.outside)))
}

/// A Nix string literal.
fn nix_string(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("\"{text}\"")
}

/// A flake whose only package is the `mesa` of the locked nixpkgs. As a
/// local flake with a lock, it shares fetched inputs, saved evaluations and
/// signature checks with every other flake.
fn mesa_flake(lock: &Value, system: &str) -> Result<String> {
    let invalid = || Error::msg("--gpu cannot read the input 'nixpkgs' in flake.lock");
    let name = root_inputs(lock)
        .and_then(|inputs| inputs["nixpkgs"].as_str())
        .ok_or_else(invalid)?;
    let original = lock["nodes"][name]["original"]
        .as_object()
        .ok_or_else(invalid)?;
    // The lock check compares the declaration with the lock, and accepts each
    // type of source only as it is usually written.
    let attributes = match original.get("type").and_then(Value::as_str) {
        Some("github" | "gitlab" | "sourcehut" | "indirect") => true,
        Some("tarball" | "file") => original.len() == 2,
        _ => false,
    };
    let input = if attributes {
        let mut input = String::new();
        for (key, value) in original {
            let value = match value {
                Value::String(text) => nix_string(text),
                Value::Bool(_) | Value::Number(_) => value.to_string(),
                _ => return Err(invalid()),
            };
            input += &format!(" {} = {value};", nix_string(key));
        }
        input
    } else {
        let url = jdix_nix_build::locked_flake_url(&lock["nodes"][name]["original"]);
        format!(" url = {};", nix_string(&url))
    };
    let system = nix_string(system);
    Ok(format!(
        "{{\n  inputs.nixpkgs = {{{input} }};\n  outputs = {{ self, nixpkgs }}: {{\n    \
         packages.{system}.mesa =\n      nixpkgs.legacyPackages.{system}.mesa or \
         nixpkgs.packages.{system}.mesa;\n  }};\n}}\n"
    ))
}

/// Write `text` to `path` unless it is there already.
fn write(path: &Path, text: &str) -> Result<()> {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    let dir = path.parent().expect("a file in a directory");
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn key(text: &str) -> String {
    hex::encode(&Sha256::digest(text)[..16])
}

/// Substitute the Mesa of `nixpkgs`. It is never built here: that takes
/// hours, and starting a program should not.
/// The path of Mesa, and the root that has jdix's store.
fn mesa(ctx: &Context, dir: &Path, source: &Source) -> Result<(PathBuf, PathBuf)> {
    // Without the overrides, which the lock already has.
    let mut session = ctx.session_for_lock()?;
    session.no_build = true;
    let reference = match &source.nixpkgs {
        Nixpkgs::Local(reference) => reference.clone(),
        Nixpkgs::Locked(lock, _) => {
            // The flake that the lock is from has been evaluated already. That says
            // nothing about a separate pin here: an input that follows one outside of
            // nixpkgs has become a pin.
            session.report = Box::new(super::Report {
                replaced_known: true,
                ..ctx.report()
            });
            let flake = mesa_flake(lock, &session.system())?;
            let lock = serde_json::to_string_pretty(lock)?;
            let dir = dir.join(key(&format!("{flake}{lock}")));
            fs::create_dir_all(&dir)?;
            write(&dir.join("flake.lock"), &lock)?;
            write(&dir.join("flake.nix"), &flake)?;
            FlakeRef::Local {
                path: dir,
                git: Some(false),
                params: Default::default(),
            }
        }
    };
    let failed = |err: &dyn std::fmt::Display| {
        let mut text = err.to_string();
        if let Nixpkgs::Locked(_, outside) = &source.nixpkgs {
            explain(&mut text, outside);
        }
        Error::msg(format!(
            "--gpu could not get Mesa from the program's nixpkgs: {text}"
        ))
    };
    let fetches = session.fetches();
    let evaluation = session
        .evaluate_available(&reference, Select::Package("mesa"), &fetches)
        .map_err(|err| failed(&err))?;
    // Older nixpkgs, such as 24.05, keeps the drivers in their own output.
    let outputs = evaluation.resolved.closure.outputs();
    let output = if outputs.contains_key("drivers") {
        "drivers"
    } else {
        "out"
    };
    let realised = session
        .realise_evaluation(&evaluation, Purpose::Build(output), &fetches)
        .map_err(|err| failed(&err))?;
    if source.project {
        // The project's lock chooses this code. The yes is to these exact
        // store paths, recorded for the flake that `mesa` comes from.
        strict::check(ctx, &evaluation.flake, &evaluation.resolved)?;
    }
    Ok((realised.path, session.root))
}

/// Say more about an input that the lock check refuses, and not how to lock the flake in
/// jdix's cache again.
fn explain(text: &mut String, outside: &[Outside]) {
    const REFUSED: &str = " does not match its lock declaration";
    if !text.contains(REFUSED) {
        return;
    }
    if let Some(end) = text.find("\nTo ") {
        text.truncate(end);
    }
    let input = |path: &[String]| format!("input {:?}{REFUSED}", path.join("/"));
    if let Some((path, target)) = outside.iter().find(|(path, _)| text.contains(&input(path))) {
        text.push_str(&format!(
            "\nthe project has '{}' follow '{}', but --gpu uses only the project's nixpkgs, \
             where this input must have the source that its flake declares",
            shown(path),
            shown(target)
        ));
    }
}

/// The nixpkgs of the first flake, with a warning when others differ: one
/// environment can hold only one Mesa.
pub fn choose(ctx: &Context, evaluations: &[(FlakeRef, Evaluation)]) -> Result<Source> {
    let mut found = evaluations
        .iter()
        .map(|(reference, evaluation)| source(reference, &evaluation.flake));
    let first = found.next().unwrap_or_else(|| Err(none_found()))?;
    // One without a nixpkgs has no Mesa to disagree about.
    if found
        .flatten()
        .any(|other| !other.nixpkgs.same(&first.nixpkgs))
    {
        ctx.warn(
            "the packages come from different versions of nixpkgs; --gpu uses the first one's Mesa, which the others may not be able to load",
        );
    }
    Ok(first)
}

/// Whether the host has the drivers where nixpkgs programs look, as NixOS
/// does. `host` is the root directory.
pub fn provided(host: &Path) -> bool {
    host.join("run/opengl-driver").exists()
}

/// Whether NVIDIA's own kernel module is loaded, rather than nouveau.
pub fn nvidia(host: &Path) -> bool {
    host.join("proc/driver/nvidia/version").exists() || host.join("sys/module/nvidia").exists()
}

/// Whether the host has a GPU that programs can render with.
pub fn present(host: &Path) -> bool {
    fs::read_dir(host.join("dev/dri")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
    })
}

/// Get Mesa for a program from what `source` returns. `current`
/// is the value a variable has when the program starts.
pub fn drivers(
    ctx: &Context,
    source: impl FnOnce() -> Result<Source>,
    current: impl Fn(&str) -> Option<OsString>,
) -> Result<Drivers> {
    let host = Path::new("/");
    if provided(host) {
        return Ok(Drivers::default());
    }
    if nvidia(host) {
        ctx.warn(
            "--gpu supplies only Mesa, which does not support NVIDIA's own driver; programs will use another GPU or render in software",
        );
    }
    let dir = dirs::cache_from(ctx.config.cache_dir.as_deref())?.join("gpu");
    let (mesa, root) = mesa(ctx, &dir, &source()?)?;
    let libraries = glx_directory(&dir, &mesa, &root)?;
    let (variables, kept) = variables(&mesa, &root, host, current)?;
    if !kept.is_empty() {
        ctx.warn(&format!(
            "--gpu leaves {} as it is; programs may not find Mesa",
            kept.join(", ")
        ));
    }
    Ok(Drivers {
        variables,
        libraries,
    })
}

/// Whether Mesa's `lib` leads to the libraries of the user's own system, as the links of
/// nixpkgs' `buildFHSEnv` do. Also by way of another package.
fn has_the_hosts_libraries(mesa: &Path, root: &Path) -> bool {
    jdix_core::is_fhs_directory_link(mesa, "lib") || on_the_host(&mesa.join("lib"), root).is_some()
}

/// Where `path` leads if that is in the user's own `/usr`. `root` has jdix's store, which
/// can be in `/usr` itself.
fn on_the_host(path: &Path, root: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    let below = |dir: &Path| dir.canonicalize().is_ok_and(|dir| real.starts_with(dir));
    let host = !below(root)
        && !below(Path::new("/nix/store"))
        && ["", "lib", "lib32", "lib64"]
            .iter()
            .any(|name| below(&Path::new("/usr").join(name)));
    host.then_some(real)
}

/// Refuse a part of Mesa that is a link to the user's own system.
fn check_own(path: &Path, root: &Path) -> Result<()> {
    match on_the_host(path, root) {
        Some(real) => Err(Error::msg(format!(
            "--gpu cannot use this Mesa: '{}' leads to '{}', which is not the package's",
            path.display(),
            real.display()
        ))),
        None => Ok(()),
    }
}

/// A directory with a link to Mesa's GLX library and nothing else, because
/// every program searches `LD_LIBRARY_PATH` first for every library.
fn glx_directory(dir: &Path, mesa: &Path, root: &Path) -> Result<Option<PathBuf>> {
    let library = mesa.join("lib").join(GLX_LIBRARY);
    if has_the_hosts_libraries(mesa, root) || !library.exists() {
        return Ok(None);
    }
    check_own(&library, root)?;
    let dir = dir.join(format!("glx-{}", key(&library.display().to_string())));
    if dir.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err(Error::msg(format!(
            "--gpu needs a cache directory without ':', not '{}'",
            dir.display()
        )));
    }
    fs::create_dir_all(&dir)?;
    match std::os::unix::fs::symlink(&library, dir.join(GLX_LIBRARY)) {
        Ok(()) => {}
        // The directory's name says where the link leads.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    Ok(Some(dir))
}

/// The `.json` files in `dir`, sorted, or none without the directory.
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(OsStr::new("json")))
        .collect();
    files.sort();
    files
}

/// `name` in the host's library directory, where distributions put it.
fn host_libraries(host: &Path, name: &str) -> Option<PathBuf> {
    let multiarch = format!("usr/lib/{}-linux-gnu", std::env::consts::ARCH);
    [multiarch.as_str(), "usr/lib64", "usr/lib"]
        .iter()
        .map(|dir| host.join(dir).join(name))
        .find(|dir| dir.is_dir())
}

type Variables = Vec<(&'static str, OsString)>;

/// The variables that lead to `mesa`, and those left alone because they, or
/// one that would replace them, have a value. The host's drivers come after
/// Mesa's: the host's own programs cannot load Mesa when their glibc is older
/// than its, and go on to the next.
fn variables(
    mesa: &Path,
    root: &Path,
    host: &Path,
    current: impl Fn(&str) -> Option<OsString>,
) -> Result<(Variables, Vec<&'static str>)> {
    let mut egl = json_files(&mesa.join("share/glvnd/egl_vendor.d"));
    // With `lib` a link to `/usr/lib`, the drivers would be the host's.
    if egl.is_empty() || has_the_hosts_libraries(mesa, root) {
        return Err(Error::msg(format!(
            "--gpu found no EGL driver in {}",
            mesa.display()
        )));
    }
    for dir in ["etc/glvnd/egl_vendor.d", "usr/share/glvnd/egl_vendor.d"] {
        egl.extend(json_files(&host.join(dir)));
    }
    let libraries = |name: &str| -> Result<Vec<PathBuf>> {
        let own = mesa.join("lib").join(name);
        if !own.is_dir() {
            return Ok(Vec::new());
        }
        check_own(&own, root)?;
        Ok([Some(own), host_libraries(host, name)]
            .into_iter()
            .flatten()
            .collect())
    };
    // Newer releases load every driver from libgallium by its own path.
    let gallium = fs::read_dir(mesa.join("lib"))?.flatten().any(|entry| {
        entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"libgallium-")
    });
    let dri = if gallium {
        Vec::new()
    } else {
        libraries("dri")?
    };
    let mut set = Vec::new();
    let mut kept = Vec::new();
    for (name, instead, paths) in [
        (EGL, &["__EGL_VENDOR_LIBRARY_DIRS"][..], egl),
        (GBM, &[], libraries("gbm")?),
        // The loader adds these to the host's drivers, unless one of the
        // others replaces the whole list.
        (
            VULKAN,
            &["VK_DRIVER_FILES", "VK_ICD_FILENAMES"],
            json_files(&mesa.join("share/vulkan/icd.d")),
        ),
        (DRI, &[], dri),
    ] {
        if paths.is_empty() {
            continue;
        }
        let taken = std::iter::once(&name)
            .chain(instead)
            .find(|name| current(name).is_some_and(|value| !value.is_empty()));
        if let Some(taken) = taken {
            kept.push(*taken);
            continue;
        }
        let value = std::env::join_paths(paths)
            .map_err(|_| Error::msg("--gpu needs driver paths without ':'"))?;
        set.push((name, value));
    }
    Ok((set, kept))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        dir
    }

    const MESA: &[&str] = &[
        "share/glvnd/egl_vendor.d/50_mesa.json",
        "share/vulkan/icd.d/b.json",
        "share/vulkan/icd.d/a.json",
        "share/vulkan/icd.d/README",
        "lib/gbm/dri_gbm.so",
        "lib/dri/radeonsi_dri.so",
        "lib/libGLX_mesa.so.0",
    ];

    fn set(
        mesa: &Path,
        host: &Path,
        current: &[(&str, &str)],
    ) -> (Vec<(&'static str, String)>, Vec<&'static str>) {
        let (set, kept) = variables(mesa, mesa, host, |name| {
            let found = current.iter().find(|(set, _)| *set == name);
            found.map(|(_, value)| OsString::from(value))
        })
        .unwrap();
        let text = |value: OsString| {
            let value = value.into_string().unwrap();
            value
                .replace(mesa.to_str().unwrap(), "M")
                .replace(host.to_str().unwrap(), "H")
        };
        let set = set.into_iter().map(|(n, v)| (n, text(v))).collect();
        (set, kept)
    }

    #[test]
    fn a_bare_host_gets_only_mesa() {
        let mesa = tree(&[MESA, &["lib/libgallium-26.3.2.so"]].concat());
        let host = tree(&[]);
        let (set, kept) = set(mesa.path(), host.path(), &[]);
        assert_eq!(
            set,
            [
                (EGL, "M/share/glvnd/egl_vendor.d/50_mesa.json".into()),
                (GBM, "M/lib/gbm".into()),
                (
                    VULKAN,
                    "M/share/vulkan/icd.d/a.json:M/share/vulkan/icd.d/b.json".into()
                ),
            ]
        );
        assert!(kept.is_empty());
    }

    #[test]
    fn the_hosts_drivers_come_after_mesa() {
        // Without libgallium, as before Mesa 24.2, drivers need their path.
        let mesa = tree(MESA);
        let arch = std::env::consts::ARCH;
        let host = tree(&[
            "etc/glvnd/egl_vendor.d/10_nvidia.json",
            "usr/share/glvnd/egl_vendor.d/50_mesa.json",
            "usr/share/vulkan/icd.d/radeon.json",
            &format!("usr/lib/{arch}-linux-gnu/gbm/dri_gbm.so"),
            &format!("usr/lib/{arch}-linux-gnu/dri/radeonsi_dri.so"),
            "usr/lib/gbm/dri_gbm.so",
        ]);
        let (set, _) = set(mesa.path(), host.path(), &[]);
        let value = |name| &set.iter().find(|(set, _)| *set == name).unwrap().1;
        assert_eq!(
            value(EGL),
            "M/share/glvnd/egl_vendor.d/50_mesa.json:\
             H/etc/glvnd/egl_vendor.d/10_nvidia.json:\
             H/usr/share/glvnd/egl_vendor.d/50_mesa.json"
        );
        assert_eq!(
            value(GBM),
            &format!("M/lib/gbm:H/usr/lib/{arch}-linux-gnu/gbm")
        );
        assert_eq!(
            value(DRI),
            &format!("M/lib/dri:H/usr/lib/{arch}-linux-gnu/dri")
        );
        // The loader adds the host's Vulkan drivers itself.
        assert!(!value(VULKAN).contains("H/"));
    }

    #[test]
    fn variables_with_a_value_are_kept() {
        let mesa = tree(MESA);
        let host = tree(&[]);
        let (set, kept) = set(
            mesa.path(),
            host.path(),
            &[(GBM, "/mine"), ("VK_DRIVER_FILES", "/icd.json"), (EGL, "")],
        );
        let names: Vec<_> = set.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, [EGL, DRI]);
        assert_eq!(kept, [GBM, "VK_DRIVER_FILES"]);
    }

    #[test]
    fn a_mesa_without_drivers_is_an_error() {
        let mesa = tree(&["lib/libother.so"]);
        let host = tree(&[]);
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
    }

    #[test]
    fn a_link_to_the_hosts_libraries_is_no_mesa() {
        // The second is by way of another link in the package.
        for (lib, lib64) in [("/usr/lib", "/usr/lib64"), ("lib64", "/usr/lib64")] {
            let mesa = tree(&MESA[..1]);
            std::os::unix::fs::symlink(lib, mesa.path().join("lib")).unwrap();
            std::os::unix::fs::symlink(lib64, mesa.path().join("lib64")).unwrap();
            let host = tree(&[]);
            assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
            assert_eq!(
                glx_directory(host.path(), mesa.path(), mesa.path()).unwrap(),
                None
            );
        }
        // By way of another package.
        let other = tree(&[]);
        std::os::unix::fs::symlink("/usr/lib", other.path().join("lib")).unwrap();
        let mesa = tree(&MESA[..1]);
        std::os::unix::fs::symlink(other.path().join("lib"), mesa.path().join("lib")).unwrap();
        let host = tree(&[]);
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
        assert_eq!(
            glx_directory(host.path(), mesa.path(), mesa.path()).unwrap(),
            None
        );
    }

    #[test]
    fn a_part_that_leads_to_the_host_is_refused() {
        let host = tree(&[]);
        let fails = |mesa: &Path, name: &str| {
            let error = variables(mesa, mesa, host.path(), |_| None).unwrap_err();
            let says = format!("/lib/{name}' leads to '/usr");
            assert!(error.to_string().contains(&says), "{error}");
        };
        let glx = [&MESA[..1], &["lib/libgallium-1.so"]].concat();
        for name in ["gbm", "dri"] {
            let mesa = tree(&[MESA[0], "lib/libother.so"]);
            std::os::unix::fs::symlink("/usr/lib", mesa.path().join("lib").join(name)).unwrap();
            fails(mesa.path(), name);
        }
        // Mesa doesn't load anything from an old `dri` next to libgallium.
        let mesa = tree(&glx);
        std::os::unix::fs::symlink("/usr/lib", mesa.path().join("lib/dri")).unwrap();
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_ok());

        let mesa = tree(&glx);
        std::os::unix::fs::symlink("/usr/bin/env", mesa.path().join("lib").join(GLX_LIBRARY))
            .unwrap();
        let cache = tree(&[]);
        assert!(glx_directory(cache.path(), mesa.path(), mesa.path()).is_err());
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_the_glx_library_goes_on_the_library_path() {
        let mesa = tree(MESA);
        let cache = tree(&[]);
        for _ in 0..2 {
            let dir = glx_directory(cache.path(), mesa.path(), mesa.path())
                .unwrap()
                .unwrap();
            let names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, [GLX_LIBRARY]);
            assert_eq!(
                fs::read_link(dir.join(GLX_LIBRARY)).unwrap(),
                mesa.path().join("lib").join(GLX_LIBRARY)
            );
        }
        let bare = tree(&["lib/libother.so"]);
        assert_eq!(
            glx_directory(cache.path(), bare.path(), bare.path()).unwrap(),
            None
        );

        let drivers = Drivers {
            variables: Vec::new(),
            libraries: Some("/glx".into()),
        };
        let path = |current: Option<&str>| drivers.library_path(current.map(OsStr::new));
        assert_eq!(path(None).unwrap(), "/glx");
        assert_eq!(path(Some("")).unwrap(), "/glx");
        assert_eq!(path(Some("/a:/b")).unwrap(), "/a:/b:/glx");
        assert_eq!(Drivers::default().library_path(None), None);
    }

    #[test]
    fn hosts_are_told_apart() {
        let bare = tree(&[]);
        assert!(!present(bare.path()) && !provided(bare.path()) && !nvidia(bare.path()));
        // A display without a render node.
        assert!(!present(tree(&["dev/dri/card0"]).path()));
        assert!(present(tree(&["dev/dri/renderD128"]).path()));
        assert!(provided(tree(&["run/opengl-driver/lib/x.so"]).path()));
        assert!(nvidia(tree(&["proc/driver/nvidia/version"]).path()));
        assert!(nvidia(tree(&["sys/module/nvidia/version"]).path()));
        assert!(!nvidia(tree(&["sys/module/nouveau/version"]).path()));
    }

    fn github(rev: &str) -> Value {
        json!({
            "locked": { "type": "github", "owner": "o", "repo": "r", "rev": rev, "narHash": rev },
            "original": { "type": "github", "owner": "o", "repo": "r" },
        })
    }

    #[test]
    fn the_lock_keeps_only_what_nixpkgs_needs() {
        let mut top = github("top");
        top["inputs"] = json!({ "lib": ["other", "lib"] });
        let mut other = github("other");
        other["inputs"] = json!({ "lib": "lib_2", "nixpkgs": ["nixpkgs"] });
        let lock = json!({
            "nodes": {
                "nixpkgs": top, "other": other, "lib_2": github("lib"),
                "unused": github("unused"),
                "root": { "inputs": { "nixpkgs": "nixpkgs", "other": "other" } },
            },
            "root": "root", "version": 7,
        });
        let mut wanted = github("top");
        wanted["inputs"] = json!({ "lib": "lib_2" });
        assert_eq!(
            locked_nixpkgs(&lock).unwrap().unwrap().0,
            json!({
                "nodes": {
                    "nixpkgs": wanted, "lib_2": github("lib"),
                    "root": { "inputs": { "nixpkgs": "nixpkgs" } },
                },
                "root": "root", "version": 7,
            })
        );
    }

    #[test]
    fn a_nixpkgs_that_follows_another_input_is_found() {
        let mut unstable = github("a");
        unstable["inputs"] = json!({ "pkgs": "deep" });
        let lock = |nixpkgs: Value| {
            json!({
                "nodes": {
                    "unstable": unstable, "deep": github("deep"),
                    "root": { "inputs": { "nixpkgs": nixpkgs, "unstable": "unstable" } },
                },
                "root": "root", "version": 7,
            })
        };
        let (found, _) = locked_nixpkgs(&lock(json!(["unstable", "pkgs"])))
            .unwrap()
            .unwrap();
        assert_eq!(found["nodes"]["deep"], github("deep"));
        assert!(found["nodes"].get("unstable").is_none());
        // One that follows itself, or nothing, is an error and ends.
        assert!(locked_nixpkgs(&lock(json!(["nixpkgs"]))).is_err());
        assert!(locked_nixpkgs(&lock(json!(["gone"]))).is_err());
        assert_eq!(locked_nixpkgs(&Value::Null).unwrap(), None);
    }

    #[test]
    fn an_ordinary_nixpkgs_is_all_that_the_lock_has() {
        let lock = json!({
            "nodes": {
                "nixpkgs": github("a"), "tool": github("tool"),
                "root": { "inputs": { "nixpkgs": "nixpkgs", "tool": "tool" } },
            },
            "root": "root", "version": 7,
        });
        let wanted = json!({
            "nodes": {
                "nixpkgs": github("a"), "root": { "inputs": { "nixpkgs": "nixpkgs" } },
            },
            "root": "root", "version": 7,
        });
        assert_eq!(locked_nixpkgs(&lock).unwrap(), Some((wanted, Vec::new())));
    }

    #[test]
    fn follows_keep_their_paths_from_nixpkgs() {
        let node = |name: &str, inputs: Value| {
            let mut node = github(name);
            node["inputs"] = inputs;
            node
        };
        // `mid` follows an input of nixpkgs, and `in` one of `mid`. `up` follows `unstable`,
        // which has nixpkgs again.
        let lock = json!({
            "nodes": {
                "unstable": node("unstable", json!({ "pkgs": "pkgs" })),
                "pkgs": node("pkgs", json!({
                    "lib": "lib", "mid": "mid", "same": ["unstable", "pkgs", "lib"],
                })),
                "mid": node("mid", json!({
                    "in": "in", "lib": ["unstable", "pkgs", "same"], "own": ["nixpkgs", "lib"],
                })),
                "in": node("in", json!({ "mid": ["unstable", "pkgs", "mid"] })),
                "lib": github("lib"),
                "root": { "inputs": {
                    "nixpkgs": ["unstable", "pkgs"], "unstable": "unstable",
                } },
            },
            "root": "root", "version": 7,
        });
        let (found, outside) = locked_nixpkgs(&lock).unwrap().unwrap();
        assert!(outside.is_empty());
        assert_eq!(
            found,
            json!({
                "nodes": {
                    "pkgs": node("pkgs", json!({
                        "lib": "lib", "mid": "mid", "same": ["nixpkgs", "lib"],
                    })),
                    "mid": node("mid", json!({
                        "in": "in", "lib": ["nixpkgs", "same"], "own": ["nixpkgs", "lib"],
                    })),
                    "in": node("in", json!({ "mid": ["nixpkgs", "mid"] })),
                    "lib": github("lib"),
                    "root": { "inputs": { "nixpkgs": "pkgs" } },
                },
                "root": "root", "version": 7,
            })
        );
    }

    #[test]
    fn a_follows_that_leaves_nixpkgs_becomes_a_pin_of_its_own() {
        let node = |name: &str, inputs: Value| {
            let mut node = github(name);
            node["inputs"] = inputs;
            node
        };
        let lock = |other: Value| {
            json!({
                "nodes": {
                    "nixpkgs": node("nixpkgs", json!({ "a": ["other"], "b": ["other"] })),
                    "other": node("other", other),
                    "lib": github("lib"),
                    "root": { "inputs": { "nixpkgs": "nixpkgs", "other": "other" } },
                },
                "root": "root", "version": 7,
            })
        };
        let inside = json!({ "lib": "lib", "same": ["other", "lib"] });
        let (found, outside) = locked_nixpkgs(&lock(inside)).unwrap().unwrap();
        let path = |text: &str| text.split('/').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            outside,
            [
                (path("nixpkgs/a"), path("other")),
                (path("nixpkgs/b"), path("other")),
            ]
        );
        let nodes = &found["nodes"];
        assert_eq!(
            nodes["nixpkgs"]["inputs"],
            json!({ "a": "other", "b": "other_" })
        );
        for (name, lib, at) in [("other", "lib", "a"), ("other_", "lib_", "b")] {
            assert_eq!(nodes[name]["locked"], github("other")["locked"]);
            assert_eq!(
                nodes[name]["inputs"],
                json!({ "lib": lib, "same": ["nixpkgs", at, "lib"] })
            );
            assert_eq!(nodes[lib], github("lib"));
        }

        // A cycle ends, and the project itself has no pin.
        let (found, _) = locked_nixpkgs(&lock(json!({ "up": ["nixpkgs"], "me": ["other"] })))
            .unwrap()
            .unwrap();
        assert_eq!(
            found["nodes"]["other"]["inputs"],
            json!({ "up": ["nixpkgs"], "me": ["nixpkgs", "a"] })
        );
        assert!(locked_nixpkgs(&lock(json!({ "me": "other" }))).is_err());
        let error = locked_nixpkgs(&lock(json!({ "up": [] }))).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("'nixpkgs/a/up' follows the project itself"),
            "{error}"
        );
    }

    #[test]
    fn a_relative_nixpkgs_is_refused() {
        let lock = json!({
            "nodes": {
                "nixpkgs": { "locked": { "type": "path", "path": "./pkgs" } },
                "root": { "inputs": { "nixpkgs": "nixpkgs" } },
            },
            "root": "root", "version": 7,
        });
        assert!(locked_nixpkgs(&lock).is_err());
    }

    #[test]
    fn the_same_nixpkgs_can_have_two_names() {
        let named = |name: &str, rev: &str| {
            Nixpkgs::Locked(
                lock_of(name, [(name.to_owned(), github(rev))].into_iter().collect()),
                Vec::new(),
            )
        };
        assert!(named("nixpkgs", "a").same(&named("root", "a")));
        assert!(!named("nixpkgs", "a").same(&named("nixpkgs", "b")));
    }

    #[test]
    fn the_flake_quotes_what_the_lock_says() {
        let mut node = github("a");
        node["original"]["ref"] = "a\"${b}\\".into();
        node["original"]["shallow"] = true.into();
        let lock = lock_of(
            "nixpkgs",
            [("nixpkgs".to_owned(), node)].into_iter().collect(),
        );
        let flake = mesa_flake(&lock, "x86_64-linux").unwrap();
        assert!(flake.contains(r#""ref" = "a\"\${b}\\";"#), "{flake}");
        assert!(flake.contains(r#""shallow" = true;"#), "{flake}");
    }

    #[test]
    fn the_flake_names_its_source_as_the_lock_check_expects() {
        let input = |original: Value| {
            let node = json!({ "locked": {}, "original": original });
            let lock = lock_of(
                "nixpkgs",
                [("nixpkgs".to_owned(), node)].into_iter().collect(),
            );
            let flake = mesa_flake(&lock, "x86_64-linux").unwrap();
            let line = flake.lines().nth(1).unwrap().trim();
            line.to_owned()
        };
        assert_eq!(
            input(json!({ "type": "git", "url": "https://x.invalid/r", "ref": "main" })),
            r#"inputs.nixpkgs = { url = "git+https://x.invalid/r?ref=main"; };"#
        );
        assert_eq!(
            input(json!({ "type": "tarball", "url": "https://x.invalid/n.tar.xz" })),
            r#"inputs.nixpkgs = { "type" = "tarball"; "url" = "https://x.invalid/n.tar.xz"; };"#
        );
        assert_eq!(
            input(json!({ "type": "indirect", "id": "nixpkgs" })),
            r#"inputs.nixpkgs = { "id" = "nixpkgs"; "type" = "indirect"; };"#
        );
    }
}
