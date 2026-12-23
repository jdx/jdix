//! Native realization of nixpkgs' `rustPlatform.fetchCargoVendor` staging
//! fixed-output derivation (`*-vendor-staging.drv`), without running a builder
//! or giving any sandbox network access.
//!
//! `fetch-cargo-vendor-util create-vendor-staging ./Cargo.lock "$out"` copies
//! `Cargo.lock` into `$out/Cargo.lock`, downloads each crates.io tarball to
//! `$out/tarballs/<name>-<version>.tar.gz`, checking each crate's SHA-256
//! checksum from `Cargo.lock`, and checks out each Git revision with its
//! submodules to `$out/git/<rev>`. Every version of the tool writes the same for
//! these, but the first one, of November 2024, left out the submodules. The
//! caller then checks the entire staging directory's NAR hash against the
//! derivation's pinned `outputHash`.

use super::npm_deps::Attributes;
use super::tar::{TarKind, TarRules, decompress, invalid, walk_tar};
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, downloadable,
    file_digest, materialize, set_mode, source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use jdix_core::redact;
use jdix_store::source::TarballLimits;
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The tool, and its name while nixpkgs had a second copy of it for this
/// derivation (April to September 2026). They differ only in the user agent and
/// the host they download from.
const TOOLS: [&str; 2] = ["fetch-cargo-vendor-util", "fetch-cargo-vendor-util-v2"];

/// What the `buildPhase` of nixpkgs' `pkgs/build-support/rust/fetch-cargo-vendor.nix`
/// does before it runs the tool, since December 2024.
const ENTER_CARGO_ROOT: &str = "\
if [ -n \"${cargoRoot-}\" ]; then
  cd \"$cargoRoot\"
fi

";

/// The `buildPhase` that nixpkgs generates, without surrounding blank space.
fn build_phase(tool: &str, enter: &str) -> String {
    format!(
        "runHook preBuild\n\n{enter}{tool} create-vendor-staging ./Cargo.lock \"$out\"\n\nrunHook postBuild"
    )
}

/// Variables of a derivation without structured attributes that `recipe` reads,
/// or that change neither the lockfile nor `$out`. Every other one must be empty.
const VARIABLES: [&str; 30] = [
    // Read by `recipe`.
    "buildPhase",
    "cargoRoot",
    "doCheck",
    "doInstallCheck",
    "dontConfigure",
    "dontFixup",
    "dontInstall",
    "dontUnpack",
    "nativeBuildInputs",
    "outputHashMode",
    "sourceRoot",
    "src",
    // Set by nixpkgs for any derivation.
    "__impureHostDeps",
    "__propagatedImpureHostDeps",
    "__propagatedSandboxProfile",
    "__sandboxProfile",
    "allowSubstitutes",
    "builder",
    "enableParallelBuilding",
    "enableParallelChecking",
    "enableParallelInstalling",
    "impureEnvVars",
    "name",
    "out",
    "outputHash",
    "outputHashAlgo",
    "outputs",
    "stdenv",
    "strictDeps",
    "system",
];

const CRATES_IO_GIT: &str = "registry+https://github.com/rust-lang/crates.io-index";
const CRATES_IO_SPARSE: &str = "sparse+https://index.crates.io/";
const CRATES_IO_DL: &str = "https://static.crates.io/crates";

/// Maximum `Cargo.lock` size read from `src`.
const MAX_CARGO_LOCK: u64 = 16 << 20;
/// Maximum size of one `.crate` tarball.
const MAX_CRATE_TARBALL: u64 = 256 << 20;
/// Maximum aggregate size of all tarballs and Git trees in one staging output,
/// and of a `src` archive when unpacked.
const MAX_VENDOR_TOTAL: u64 = 1 << 30;
/// Maximum number of crates in one `Cargo.lock`.
const MAX_CRATES: usize = 10_000;
/// Maximum number of packages in one `Cargo.lock`, with those of the workspace,
/// and of checksums in its metadata.
const MAX_ENTRIES: usize = 2 * MAX_CRATES;
/// Maximum number of Git revisions in one `Cargo.lock`.
const MAX_GIT_TREES: usize = 256;

/// A bound `src` input and where the builder looks for `Cargo.lock` in it.
#[derive(Clone, Debug)]
pub(super) struct CargoVendorStaging {
    /// Declared input providing `src`.
    pub(super) src: SourceInput,
    /// The clean relative directory below that input, if `src` names one.
    src_dir: Option<String>,
    /// The clean `sourceRoot`: the name of the unpacked source, and maybe a
    /// directory inside it.
    source_root: Option<String>,
    /// Optional clean relative subdirectory inside the source root.
    cargo_root: Option<String>,
    /// Whether stdenv's `configurePhase` runs, which starts a `configure` script.
    configures: bool,
    /// Whether the tool may be its first version, which left out the submodules
    /// of Git dependencies. nixpkgs changed that before it changed `buildPhase`,
    /// so the derivation does not tell.
    maybe_without_submodules: bool,
}

/// Recognize nixpkgs' `fetchCargoVendor` staging derivation, with or without
/// structured attributes: a stdenv derivation with the tool among its
/// `nativeBuildInputs` and in its `buildPhase`. Anything that could alter
/// `Cargo.lock` or `$out` then fails closed.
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
    let tools = attrs.get("nativeBuildInputs").ok()?;
    let phase = attrs.get("buildPhase").ok()?;
    let tool = TOOLS.into_iter().find(|tool| {
        phase.contains(&format!("{tool} create-vendor-staging"))
            && store_names(&tools)
                .flatten()
                .any(|name| base_name(name) == *tool)
    })?;
    Some(
        parse(&attrs, tool, &tools, &phase, method, inputs, input_outputs).map(|staging| Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::CargoVendorStaging(staging),
            fallback: false,
        }),
    )
}

/// The store object names in a list of store paths, or nothing for another word.
fn store_names(paths: &str) -> impl Iterator<Item = Option<&str>> {
    paths.split_ascii_whitespace().map(|path| {
        path.strip_prefix(STORE)
            .filter(|name| check_name(name).is_ok())
    })
}

/// A file name without a store hash, as stdenv's `stripHash` returns it.
fn base_name(name: &str) -> &str {
    match name.split_at_checked(32) {
        Some((hash, rest))
            if hash
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()) =>
        {
            rest.strip_prefix('-').unwrap_or(name)
        }
        _ => name,
    }
}

/// Whether nixpkgs itself lists the package `name` for this derivation.
fn is_stock_tool(name: &str) -> bool {
    let name = base_name(name);
    TOOLS.contains(&name)
        || ["nss-cacert", "nix-prefetch-git"].iter().any(|tool| {
            name.strip_prefix(tool)
                .is_some_and(|version| version.is_empty() || version.starts_with('-'))
        })
}

fn parse(
    attrs: &Attributes<'_>,
    tool: &str,
    tools: &str,
    phase: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<CargoVendorStaging, String> {
    if method != Method::Nar {
        return Err("cargo-vendor-staging requires a recursive output".into());
    }
    match attrs.get("outputHashMode")?.as_str() {
        "" | "recursive" | "nar" => {}
        "flat" => return Err("outputHashMode disagrees with the output".into()),
        other => return Err(format!("outputHashMode {other} is unsupported")),
    }
    let plain = attrs.structured.is_none();
    let phase = phase.trim();
    // The first version did not know `cargoRoot`.
    let first = plain && phase == build_phase(TOOLS[0], "");
    if !first && phase != build_phase(tool, ENTER_CARGO_ROOT) {
        return Err("unsupported cargo-vendor-staging buildPhase".into());
    }
    // nixpkgs has set `dontConfigure` since February 2025.
    let configures = !attrs.flag("dontConfigure")?;
    if (configures && !plain) || !attrs.flag("dontInstall")? || !attrs.flag("dontFixup")? {
        return Err(
            "cargo-vendor-staging requires dontConfigure, dontInstall, and dontFixup".into(),
        );
    }
    if attrs.flag("dontUnpack")? {
        return Err("cargo-vendor-staging dontUnpack is unsupported".into());
    }
    if attrs.flag("doCheck")? || attrs.flag("doInstallCheck")? {
        return Err("cargo-vendor-staging doCheck/doInstallCheck is unsupported".into());
    }
    for key in STDENV_HOOKS {
        if key != "sourceRoot" && !attrs.get(key)?.is_empty() {
            return Err(format!("cargo-vendor-staging {key} is unsupported"));
        }
    }
    if plain {
        if let Some((key, _)) = attrs
            .env
            .iter()
            .find(|(key, value)| !value.is_empty() && !VARIABLES.contains(&key.as_str()))
        {
            return Err(format!("cargo-vendor-staging {key} is unsupported"));
        }
        // The setup hook of another package could do anything.
        if !store_names(tools).all(|name| name.is_some_and(is_stock_tool)) {
            return Err("custom cargo-vendor-staging nativeBuildInputs are unsupported".into());
        }
    } else if attrs.env.len() != 1 || attrs.exported_keys().next().is_some() {
        return Err("custom cargo-vendor-staging env is unsupported".into());
    }

    // `src` may be a directory inside a store object, as with
    // `src = "${finalAttrs.src}/native/nif"`.
    let src_path = attrs.get("src")?;
    let (object, src_dir) = match src_path
        .strip_prefix(STORE)
        .and_then(|rest| rest.split_once('/'))
    {
        None => (src_path.as_str(), None),
        Some((name, dir)) if is_clean_relative(dir) => {
            (&src_path[..STORE.len() + name.len()], Some(dir.to_owned()))
        }
        Some(_) => return Err(format!("unsupported cargo-vendor-staging src {src_path}")),
    };
    let src = source_input(object, inputs, input_outputs)
        .ok_or("cargo-vendor-staging requires src among the inputs")?;

    let directory = |key: &str| {
        let value = attrs.get(key)?;
        let trimmed = value.trim_end_matches('/');
        match value.as_str() {
            "" => Ok(None),
            _ if is_clean_relative(trimmed) => Ok(Some(trimmed.to_owned())),
            _ => Err(format!("unsupported {key} {value}")),
        }
    };
    let cargo_root = match attrs.get("cargoRoot")?.as_str() {
        "." => None,
        _ if first => None,
        _ => directory("cargoRoot")?,
    };
    Ok(CargoVendorStaging {
        src,
        src_dir,
        source_root: directory("sourceRoot")?,
        cargo_root,
        configures,
        maybe_without_submodules: first,
    })
}

/// Whether `path` is relative and names every directory on the way plainly.
fn is_clean_relative(path: &str) -> bool {
    !path.contains(['\\', '\0']) && !path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// Realize a `fetchCargoVendor` staging directory under `out_path`.
pub(super) fn realize(
    drv: &str,
    staging: &CargoVendorStaging,
    pool: &Pool,
    out_path: &Path,
    matches: &dyn Fn(&Path) -> Result<bool, BuildError>,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let object = pool.get(&staging.src.name).ok_or_else(|| {
        Invalid(format!(
            "missing cargo-vendor src {STORE}{}",
            staging.src.name
        ))
    })?;
    let lock_bytes = read_lock(drv, staging, &object.path, out_path)?;
    let lock_text = std::str::from_utf8(&lock_bytes)
        .map_err(|_| failed("Cargo.lock is not valid UTF-8".into()))?;
    let lock = parse_cargo_lock(lock_text, drv)?;

    fs::create_dir(out_path)?;
    let out_lock = out_path.join("Cargo.lock");
    let mut lock_file = fs::File::create_new(&out_lock)?;
    lock_file.write_all(&lock_bytes)?;
    lock_file.sync_all()?;
    drop(lock_file);
    set_mode(&out_lock, 0o444)?;

    let git_bytes = fetch_git_trees(drv, &lock.git, true, out_path, upstream)?;
    fetch_crates(drv, lock.crates, git_bytes, out_path, upstream)?;
    if !staging.maybe_without_submodules {
        return Ok(());
    }

    let git_dir = out_path.join("git");
    let mut nested = lock.git;
    nested.retain(|rev, _| fs::symlink_metadata(git_dir.join(rev).join(".gitmodules")).is_ok());
    if nested.is_empty() || matches(out_path)? {
        return Ok(());
    }
    for rev in nested.keys() {
        fs::remove_dir_all(git_dir.join(rev))?;
    }
    fetch_git_trees(drv, &nested, false, out_path, upstream)?;
    Ok(())
}

/// Download each crate to `tarballs/<name>-<version>.tar.gz`. `total_bytes` is
/// the size of what the output has already.
fn fetch_crates(
    drv: &str,
    crates: Vec<CratePackage>,
    mut total_bytes: u64,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    if crates.is_empty() {
        return Ok(());
    }
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let tarballs_dir = out_path.join("tarballs");
    fs::create_dir(&tarballs_dir)?;

    let mut seen: BTreeMap<(String, String), String> = BTreeMap::new();
    for pkg in crates {
        let key = (pkg.name.clone(), pkg.version.clone());
        if let Some(prev) = seen.get(&key) {
            if prev == &pkg.checksum {
                continue;
            }
            return Err(failed(format!(
                "conflicting checksums for crate {}-{} in Cargo.lock",
                pkg.name, pkg.version
            )));
        }
        seen.insert(key, pkg.checksum.clone());

        let url = format!("{CRATES_IO_DL}/{}/{}/download", pkg.name, pkg.version);
        let mut body = upstream
            .get(&url)
            .map_err(|source| BuildError::fetch(&url, source))?;

        let tarball_path = tarballs_dir.join(format!("{}-{}.tar.gz", pkg.name, pkg.version));
        let mut file = fs::File::create_new(&tarball_path)?;
        let limit = MAX_CRATE_TARBALL.min(MAX_VENDOR_TOTAL.saturating_sub(total_bytes));
        let copied = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
        file.sync_all()?;
        drop(file);
        if copied > limit {
            return Err(failed(format!(
                "crate {}-{} exceeds download size limit",
                pkg.name, pkg.version
            )));
        }
        total_bytes += copied;

        let mut check_file = fs::File::open(&tarball_path)?;
        let actual = hex::encode(file_digest::<Sha256>(&mut check_file)?);
        if actual != pkg.checksum {
            return Err(failed(format!(
                "crate {}-{} checksum mismatch: got {actual}, expected {}",
                pkg.name, pkg.version, pkg.checksum
            )));
        }
        set_mode(&tarball_path, 0o444)?;
    }
    Ok(())
}

/// Check out each Git revision to `git/<rev>` as `nix-prefetch-git` does, with
/// `--fetch-submodules` if `submodules`, and return the size of all of them.
fn fetch_git_trees(
    drv: &str,
    trees: &BTreeMap<String, String>,
    submodules: bool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<u64, BuildError> {
    if trees.is_empty() {
        return Ok(0);
    }
    let super::Upstream::Send(send) = upstream else {
        return Err(Unsupported(format!(
            "fixed-output derivation {drv}: git dependencies require Fetcher::with_requests"
        )));
    };
    let git_dir = out_path.join("git");
    fs::create_dir_all(&git_dir)?;
    // One budget for all of them.
    let all = TarballLimits::default();
    let max = all.nar_bytes.min(MAX_VENDOR_TOTAL as usize);
    let mut left = TarballLimits {
        nar_bytes: max,
        ..all
    };
    for (rev, url) in trees {
        let archive = crate::sources::fetch_git_fixed(
            &mut |request| send(request),
            url,
            rev,
            submodules,
            None,
            left,
            drv,
        )?;
        let tree = archive.index()?;
        left.nar_bytes = left.nar_bytes.saturating_sub(tree.nar_size());
        left.entries = left.entries.saturating_sub(archive.entries());
        materialize(&tree, &git_dir.join(rev))?;
    }
    Ok((max - left.nar_bytes) as u64)
}

/// The `Cargo.lock` that the tool finds after stdenv unpacked `src`.
fn read_lock(
    drv: &str,
    staging: &CargoVendorStaging,
    object: &Path,
    out_path: &Path,
) -> Result<Vec<u8>, BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let unsupported =
        |reason: String| Unsupported(format!("fixed-output derivation {drv}: {reason}"));
    let name = &staging.src.name;
    let meta = fs::symlink_metadata(object)?;
    if meta.is_file() && staging.src_dir.is_none() {
        // stdenv chooses how to unpack a file by its name.
        if ![".tar", ".tar.gz", ".tgz"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        {
            return Err(unsupported(format!(
                "cargo-vendor-staging requires a directory or a gzip or plain tar archive, not {name}"
            )));
        }
        let scratch = out_path.with_file_name(".cargo-vendor-src.tar");
        let bytes = lock_in_archive(object, &scratch, staging)
            .map_err(|err| failed(format!("source {name}: {err}")))?;
        fs::remove_file(&scratch)?;
        return Ok(bytes);
    }
    if !meta.is_dir() {
        return Err(unsupported(
            "cargo-vendor-staging requires a directory src".into(),
        ));
    }
    let below = match &staging.source_root {
        None => None,
        Some(root) => {
            // stdenv copies a directory to its own name without the store hash.
            let copy = staging.src_dir.as_deref().unwrap_or(name);
            let copy = base_name(copy.rsplit('/').next().unwrap_or(copy));
            let (first, below) = split_first(root);
            if first != copy {
                return Err(unsupported(format!(
                    "sourceRoot {root} is not in the source, which is unpacked to {copy}"
                )));
            }
            below
        }
    };
    let root = resolve_directory(
        object,
        &[
            ("src directory", staging.src_dir.as_deref()),
            ("sourceRoot", below),
        ],
        drv,
    )?;
    if staging.configures && fs::symlink_metadata(root.join("configure")).is_ok() {
        return Err(unsupported(CONFIGURES.into()));
    }
    let lock_path = resolve_lock_path(&root, staging.cargo_root.as_deref(), drv)?;
    let mut bytes = Vec::new();
    fs::File::open(&lock_path)?
        .take(MAX_CARGO_LOCK + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CARGO_LOCK {
        return Err(failed("Cargo.lock exceeds 16 MiB".into()));
    }
    Ok(bytes)
}

const CONFIGURES: &str = "cargo-vendor-staging would run the source's configure script";

/// The first directory of a clean path, and the rest of it.
fn split_first(path: &str) -> (&str, Option<&str>) {
    match path.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (path, None),
    }
}

/// Read `Cargo.lock` from the tar archive `src`, whose only top-level directory
/// is the source root. Nothing else is unpacked, and names and sizes are only
/// compared. `scratch` receives the archive without its compression.
fn lock_in_archive(
    src: &Path,
    scratch: &Path,
    staging: &CargoVendorStaging,
) -> io::Result<Vec<u8>> {
    let (mut top, below) = match staging.source_root.as_deref().map(split_first) {
        Some((first, below)) => (Some(first.to_owned()), below),
        None => (None, None),
    };
    let in_root = |last: &[&str]| -> Vec<String> {
        below
            .into_iter()
            .flat_map(|path| path.split('/'))
            .chain(last.iter().flat_map(|path| path.split('/')))
            .map(str::to_owned)
            .collect()
    };
    let lock = match &staging.cargo_root {
        Some(root) => in_root(&[root, "Cargo.lock"]),
        None => in_root(&["Cargo.lock"]),
    };
    let configure = in_root(&["configure"]);

    let len = decompress(src, scratch, MAX_VENDOR_TOTAL)?;
    let mut tar = fs::File::open(scratch)?;
    let rules = TarRules {
        refused: &["path", "linkpath", "size"],
        directories: true,
        keep_extensions: true,
    };
    let mut found = None;
    walk_tar(
        &mut tar,
        len,
        rules,
        |_| true,
        |member| {
            let joined;
            let name = match &member.extended_name {
                Some(name) => name,
                None => {
                    let (prefix, name) = member.header_name()?;
                    joined = match prefix {
                        "" => name.to_owned(),
                        _ => format!("{prefix}/{name}"),
                    };
                    &joined
                }
            };
            if name.starts_with('/') || name.split('/').any(|part| part == "..") {
                return Err(invalid("a name leaves the archive"));
            }
            let mut parts = name.split('/').filter(|part| !matches!(*part, "" | "."));
            let Some(first) = parts.next() else {
                return Ok(());
            };
            let mut parts = parts.peekable();
            let nested = parts.peek().is_some();
            // stdenv looks for directories with `*`, which skips hidden names.
            if first.starts_with('.') && top.as_deref() != Some(first) {
                return Ok(());
            }
            if !nested && member.kind != TarKind::Directory {
                return match member.kind {
                    TarKind::Symlink => Err(invalid("a symlink at the top level")),
                    _ => Ok(()),
                };
            }
            match &top {
                None => top = Some(first.to_owned()),
                Some(top) if top != first => {
                    return Err(invalid("several directories at the top level"));
                }
                Some(_) => {}
            }
            // How much of the path to `Cargo.lock` this name is.
            let mut path = lock.iter();
            let mut script = configure.iter();
            let (mut on_path, mut is_script) = (true, true);
            for part in parts {
                on_path &= path.next().is_some_and(|want| want == part);
                is_script &= script.next().is_some_and(|want| want == part);
                if !on_path && !is_script {
                    return Ok(());
                }
            }
            if staging.configures && is_script && script.next().is_none() {
                return Err(io::Error::new(io::ErrorKind::Unsupported, CONFIGURES));
            }
            if !on_path || member.kind == TarKind::Directory {
                return Ok(());
            }
            if path.next().is_some() || member.kind != TarKind::File {
                return Err(invalid("a link or file on the way to Cargo.lock"));
            }
            if member.size > MAX_CARGO_LOCK {
                return Err(invalid("Cargo.lock exceeds 16 MiB"));
            }
            if found.replace((member.offset, member.size)).is_some() {
                return Err(invalid("more than one Cargo.lock at the same place"));
            }
            Ok(())
        },
    )?;
    let (offset, size) = found.ok_or_else(|| invalid("missing Cargo.lock"))?;
    tar.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; size as usize];
    tar.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Resolve the clean relative directories `parts` one below the other, without
/// following symlinks below the object.
fn resolve_directory(
    object: &Path,
    parts: &[(&str, Option<&str>)],
    drv: &str,
) -> Result<PathBuf, BuildError> {
    let mut dir = object.to_path_buf();
    for (what, path) in parts {
        let Some(path) = path else { continue };
        for part in path.split('/') {
            dir.push(part);
            let meta = fs::symlink_metadata(&dir).map_err(|err| BuildError::Fixed {
                drv: drv.to_owned(),
                reason: format!("missing {what} {path}: {err}"),
            })?;
            if !meta.is_dir() {
                return Err(BuildError::Fixed {
                    drv: drv.to_owned(),
                    reason: format!("{what} {path} is not a directory"),
                });
            }
        }
    }
    Ok(dir)
}

/// `Cargo.lock` in `cargo_root` below the source root `root`.
fn resolve_lock_path(
    root: &Path,
    cargo_root: Option<&str>,
    drv: &str,
) -> Result<PathBuf, BuildError> {
    let mut dir = resolve_directory(root, &[("cargoRoot", cargo_root)], drv)?;
    dir.push("Cargo.lock");
    let meta = fs::symlink_metadata(&dir).map_err(|err| BuildError::Fixed {
        drv: drv.to_owned(),
        reason: format!("missing Cargo.lock: {err}"),
    })?;
    if !meta.is_file() {
        return Err(BuildError::Fixed {
            drv: drv.to_owned(),
            reason: "Cargo.lock is not a regular file".into(),
        });
    }
    Ok(dir)
}

#[derive(Debug, PartialEq, Eq)]
struct CratePackage {
    name: String,
    version: String,
    checksum: String,
}

#[derive(Default)]
struct RawPackage {
    name: Option<String>,
    version: Option<String>,
    source: Option<String>,
    checksum: Option<String>,
}

enum Section {
    Root,
    Package,
    Metadata,
    Other,
}

/// What a `Cargo.lock` pins.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lock {
    /// The packages from crates.io.
    crates: Vec<CratePackage>,
    /// The URL for each Git revision. The tool uses the last one, too.
    git: BTreeMap<String, String>,
}

/// The URL and the revision in a Git `source`, as the tool's regular expression
/// reads them: `git+<url>[?(rev|tag|branch)=<value>]#<rev>`.
fn git_source(source: &str) -> Option<(&str, &str)> {
    let (url, rev) = source.strip_prefix("git+")?.rsplit_once('#')?;
    let url = match url.split_once('?') {
        None => url,
        Some((url, query)) => {
            let (key, _) = query.split_once('=')?;
            matches!(key, "rev" | "tag" | "branch").then_some(url)?
        }
    };
    let is_commit = rev.len() == 40
        && rev
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (is_commit && downloadable(url) && !url.contains('#')).then_some((url, rev))
}

/// Parse `Cargo.lock` (v1, v2, v3, v4) without external TOML dependencies.
/// Returns all packages from crates.io and Git; fails closed on custom
/// registries, missing checksums, or malformed syntax. Packages and checksums are
/// counted before they are kept.
fn parse_cargo_lock(text: &str, drv: &str) -> Result<Lock, BuildError> {
    let bad = |msg: &str| BuildError::Fixed {
        drv: drv.to_owned(),
        reason: format!("invalid Cargo.lock: {msg}"),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut section = Section::Root;
    let mut raw_packages: Vec<RawPackage> = Vec::new();
    let mut metadata: BTreeMap<String, String> = BTreeMap::new();

    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        if ch == '#' {
            skip_line(&mut chars);
            continue;
        }
        if ch == '[' {
            chars.next();
            let is_array = chars.peek() == Some(&'[');
            if is_array {
                chars.next();
            }
            let mut header = String::new();
            loop {
                match chars.next() {
                    Some(']') => break,
                    Some('\n' | '\r') | None => return Err(bad("unterminated section header")),
                    Some(c) => header.push(c),
                }
            }
            if is_array && chars.next() != Some(']') {
                return Err(bad("unterminated array table header"));
            }
            let header = header.trim();
            section = match (is_array, header) {
                (true, "package") => {
                    if raw_packages.len() == MAX_ENTRIES {
                        return Err(bad(&format!("more than {MAX_ENTRIES} packages")));
                    }
                    raw_packages.push(RawPackage::default());
                    Section::Package
                }
                (false, "metadata") => Section::Metadata,
                _ => Section::Other,
            };
            continue;
        }

        let key = parse_key(&mut chars).map_err(bad)?;
        skip_inline_ws(&mut chars);
        if chars.next() != Some('=') {
            return Err(bad("expected '=' after key"));
        }
        skip_inline_ws(&mut chars);
        let value = parse_value(&mut chars).map_err(bad)?;

        match section {
            Section::Package => {
                let pkg = raw_packages
                    .last_mut()
                    .ok_or_else(|| bad("missing package"))?;
                if let Some(s) = value {
                    match key.as_str() {
                        "name" => pkg.name = Some(s),
                        "version" => pkg.version = Some(s),
                        "source" => pkg.source = Some(s),
                        "checksum" => pkg.checksum = Some(s),
                        _ => {}
                    }
                }
            }
            Section::Metadata => {
                if let Some(s) = value
                    && key.starts_with("checksum ")
                {
                    if metadata.len() == MAX_ENTRIES {
                        return Err(bad(&format!("more than {MAX_ENTRIES} checksums")));
                    }
                    metadata.insert(key, s);
                }
            }
            Section::Root | Section::Other => {}
        }
    }

    let mut lock = Lock::default();
    for raw in raw_packages {
        let name = raw.name.ok_or_else(|| bad("package missing name"))?;
        let version = raw.version.ok_or_else(|| bad("package missing version"))?;
        let Some(source) = raw.source else {
            continue;
        };
        if source == CRATES_IO_GIT || source == CRATES_IO_SPARSE {
            let checksum = match raw.checksum {
                Some(c) => c,
                None => {
                    let meta_key = format!("checksum {name} {version} ({source})");
                    metadata
                        .get(&meta_key)
                        .cloned()
                        .ok_or_else(|| bad(&format!("missing checksum for {name} {version}")))?
                }
            };
            if !valid_crate_name(&name) || !valid_crate_version(&version) {
                return Err(bad(&format!(
                    "invalid crate name or version: {name} {version}"
                )));
            }
            if !valid_sha256_hex(&checksum) {
                return Err(bad(&format!("invalid checksum for {name} {version}")));
            }
            if lock.crates.len() == MAX_CRATES {
                return Err(bad(&format!("more than {MAX_CRATES} crates")));
            }
            lock.crates.push(CratePackage {
                name,
                version,
                checksum,
            });
        } else if source.starts_with("git+") {
            let (url, rev) = git_source(&source).ok_or_else(|| {
                Unsupported(format!(
                    "fixed-output derivation {drv}: cargo-vendor-staging unsupported git source {}",
                    redact::named(&source)
                ))
            })?;
            lock.git.insert(rev.to_owned(), url.to_owned());
            if lock.git.len() > MAX_GIT_TREES {
                return Err(bad(&format!("more than {MAX_GIT_TREES} git revisions")));
            }
        } else {
            return Err(Unsupported(format!(
                "fixed-output derivation {drv}: cargo-vendor-staging unsupported crate source {}",
                redact::named(&source)
            )));
        }
    }
    Ok(lock)
}

fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_crate_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && !version.starts_with('.')
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+_".contains(&b))
}

fn valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn skip_line(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if c == '\n' {
            break;
        }
    }
}

fn skip_inline_ws(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while matches!(chars.peek(), Some(' ' | '\t')) {
        chars.next();
    }
}

fn parse_key(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Result<String, &'static str> {
    match chars.peek() {
        Some('"') => parse_basic_string(chars),
        Some('\'') => parse_literal_string(chars),
        Some(_) => {
            let mut key = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    key.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            if key.is_empty() {
                Err("empty key")
            } else {
                Ok(key)
            }
        }
        None => Err("unexpected end of file"),
    }
}

/// Parse a TOML value. Returns `Some(string)` for string values and `None` for
/// arrays, numbers, booleans, or inline tables that `Cargo.lock` uses for
/// fields we ignore (such as `dependencies` and `version`).
fn parse_value(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<Option<String>, &'static str> {
    match chars.peek() {
        Some('"') => parse_basic_string(chars).map(Some),
        Some('\'') => parse_literal_string(chars).map(Some),
        Some('[') => {
            chars.next();
            let mut depth = 1usize;
            while depth > 0 {
                match chars.peek() {
                    Some('"') => {
                        let _ = parse_basic_string(chars)?;
                    }
                    Some('\'') => {
                        let _ = parse_literal_string(chars)?;
                    }
                    Some('#') => skip_line(chars),
                    Some('[') => {
                        chars.next();
                        depth += 1;
                    }
                    Some(']') => {
                        chars.next();
                        depth -= 1;
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => return Err("unterminated array"),
                }
            }
            Ok(None)
        }
        Some('{') => {
            chars.next();
            let mut depth = 1usize;
            while depth > 0 {
                match chars.peek() {
                    Some('"') => {
                        let _ = parse_basic_string(chars)?;
                    }
                    Some('\'') => {
                        let _ = parse_literal_string(chars)?;
                    }
                    Some('{') => {
                        chars.next();
                        depth += 1;
                    }
                    Some('}') => {
                        chars.next();
                        depth -= 1;
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => return Err("unterminated inline table"),
                }
            }
            Ok(None)
        }
        Some(_) => {
            // Bare scalar (integer, bool, etc.) up to newline or comment.
            while let Some(&c) = chars.peek() {
                if c == '\n' || c == '\r' || c == '#' {
                    break;
                }
                chars.next();
            }
            Ok(None)
        }
        None => Err("missing value"),
    }
}

fn parse_basic_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, &'static str> {
    if chars.next() != Some('"') {
        return Err("expected '\"'");
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                Some('f') => out.push('\u{000C}'),
                Some('u') => out.push(parse_unicode_escape(chars, 4)?),
                Some('U') => out.push(parse_unicode_escape(chars, 8)?),
                _ => return Err("invalid string escape"),
            },
            '\n' | '\r' => return Err("unterminated string"),
            other => out.push(other),
        }
    }
    Err("unterminated string")
}

fn parse_unicode_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    digits: usize,
) -> Result<char, &'static str> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let c = chars.next().ok_or("incomplete unicode escape")?;
        hex.push(c);
    }
    let code = u32::from_str_radix(&hex, 16).map_err(|_| "invalid unicode escape")?;
    char::from_u32(code).ok_or("invalid unicode scalar")
}

fn parse_literal_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, &'static str> {
    if chars.next() != Some('\'') {
        return Err("expected '\\''");
    }
    let mut out = String::new();
    for c in chars.by_ref() {
        match c {
            '\'' => return Ok(out),
            '\n' | '\r' => return Err("unterminated literal string"),
            other => out.push(other),
        }
    }
    Err("unterminated literal string")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v3_and_v4_cargo_lock() {
        let lock = r#"
# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "my-app"
version = "0.1.0"
dependencies = [
 "serde",
]

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"

[[package]]
name = "itoa"
version = "1.0.11"
source = "sparse+https://index.crates.io/"
checksum = "49f1f14873335454500d59611f1cf4a4b0f786f9ac11f4312a78e4cf2566695b"
"#;
        let pkgs = parse_cargo_lock(lock, "test.drv").unwrap().crates;
        assert_eq!(
            pkgs,
            vec![
                CratePackage {
                    name: "serde".into(),
                    version: "1.0.210".into(),
                    checksum: "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"
                        .into(),
                },
                CratePackage {
                    name: "itoa".into(),
                    version: "1.0.11".into(),
                    checksum: "49f1f14873335454500d59611f1cf4a4b0f786f9ac11f4312a78e4cf2566695b"
                        .into(),
                },
            ]
        );
    }

    #[test]
    fn parses_v1_cargo_lock_with_metadata_checksums() {
        let lock = r#"
[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[metadata]
"checksum serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)" = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
"#;
        let pkgs = parse_cargo_lock(lock, "test.drv").unwrap().crates;
        assert_eq!(pkgs.len(), 1);
        assert_eq!(
            pkgs[0].checksum,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn reads_git_sources() {
        let rev = "0123456789abcdef0123456789abcdef01234567";
        for query in ["", "?rev=0123456", "?tag=v1", "?branch=a?b"] {
            let source = format!("git+https://example.invalid/foo.git{query}#{rev}");
            let expected = ("https://example.invalid/foo.git", rev);
            assert_eq!(git_source(&source), Some(expected), "{source}");
        }
        for source in [
            format!("git+https://example.invalid/foo#x#{rev}"),
            format!("git+https://user@example.invalid/foo#{rev}"),
            format!("git+https://example.invalid/foo?path=x#{rev}"),
            format!("git+file:///foo#{rev}"),
            format!("git+https://example.invalid/foo#{}", rev.to_uppercase()),
        ] {
            assert_eq!(git_source(&source), None, "{source}");
        }
    }

    #[test]
    fn counts_the_entries_of_a_lockfile() {
        let error = |lock: String| parse_cargo_lock(&lock, "test.drv").unwrap_err().to_string();
        let packages = "[[package]]\n".repeat(MAX_ENTRIES + 1);
        assert!(error(packages).contains("packages"));
        let checksums: String = (0..=MAX_ENTRIES)
            .map(|n| format!("\"checksum {n}\"=\"\"\n"))
            .collect();
        assert!(error(format!("[metadata]\n{checksums}")).contains("checksums"));
        let package = |n: usize, source: &str| {
            format!("[[package]]\nname=\"a\"\nversion=\"{n}\"\nsource=\"{source}\"\n")
        };
        let crates: String = (0..=MAX_CRATES)
            .map(|n| package(n, CRATES_IO_SPARSE) + &format!("checksum=\"{}\"\n", "0".repeat(64)))
            .collect();
        assert!(error(crates).contains("crates"));
        let revisions: String = (0..=MAX_GIT_TREES)
            .map(|n| package(n, &format!("git+https://example.invalid/a#{n:040x}")))
            .collect();
        assert!(error(revisions).contains("git revisions"));
    }

    #[test]
    fn rejects_custom_registry() {
        let custom_lock = r#"
[[package]]
name = "bar"
version = "0.1.0"
source = "sparse+https://private.example.invalid/index/"
checksum = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
"#;
        let err = parse_cargo_lock(custom_lock, "test.drv").unwrap_err();
        assert!(matches!(err, Unsupported(_)));
        assert!(err.to_string().contains("unsupported crate source"));
    }
}
