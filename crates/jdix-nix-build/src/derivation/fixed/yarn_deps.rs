//! Native realization of nixpkgs' `yarn-berry_4.fetchYarnBerryDeps` fixed-output
//! derivation (`*-offline.drv`), without running a builder or giving any sandbox
//! network access.
//!
//! `yarn-berry-fetcher` fills Yarn's offline cache from `yarn.lock`: one ZIP
//! archive for each registry package, converted from its npm tarball the way
//! Yarn does it. `yarn.lock` pins the SHA-512 of the archive and not of the
//! tarball, except for packages with `conditions`, which Yarn does not fetch
//! everywhere. `missing-hashes.json` has those. Yarn creates patched packages
//! again from the cache, so they are not in it.
//!
//! Each archive is checked against its SHA-512 here and the caller checks the
//! NAR hash of the output against the derivation's pinned `outputHash`. Only
//! uncompressed archives of Yarn 4 (cache key `10c0`) are known.

use super::npm_deps::{Attributes, Integrity, normal_url, read_file, read_lock, write_file};
use super::pnpm_deps::is_package_name;
use super::tar::{MAX_NAMES, TarKind, TarRules, decompress, invalid, walk_tar};
use super::yaml::{TOO_MANY_FLOWS, Yaml};
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, set_mode,
    source_directory, source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use jdix_core::redact;
use serde_json::{Map, Value};
use sha2::{Digest, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const YARN_LOCK: &str = "yarn.lock";
const MISSING_HASHES: &str = "missing-hashes.json";
const REGISTRY: &str = "https://registry.npmjs.org/";
/// Yarn 4's cache version and compression level 0.
const CACHE_KEY: &str = "10c0";

const MAX_PACKAGES: usize = 10_000;
/// One downloaded tarball.
const MAX_TARBALL: u64 = 256 << 20;
/// All downloaded and all unpacked tarballs, which are streamed through the disk.
const MAX_DOWNLOADS: u64 = 4 << 30;
const MAX_UNPACKED: u64 = 16 << 30;
/// Entries of one ZIP archive without extensions.
const MAX_ENTRIES: usize = u16::MAX as usize - 1;
/// Nested directories, which is also the limit for an output.
const MAX_DEPTH: usize = 256;

const BUILD_PHASE: &str = "runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
yarn-berry-fetcher fetch $yarnLock $missingHashes

runHook postBuild";

/// What `fetchYarnBerryDeps` reads.
#[derive(Debug)]
pub(super) struct YarnDeps {
    /// A directory with a `yarn.lock` in its root, or the lockfile itself.
    lock: SourceInput,
    lock_is_file: bool,
    missing_hashes: Option<SourceInput>,
}

impl YarnDeps {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        std::iter::once(&self.lock)
            .chain(&self.missing_hashes)
            .collect()
    }
}

/// Recognize nixpkgs' `fetchYarnBerryDeps`, with or without structured
/// attributes: a stdenv derivation with `yarn-berry-fetcher` among its
/// `nativeBuildInputs` and in its `buildPhase`. Anything that could alter the
/// lockfile or `$out` then fails closed.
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
    if !phase.contains("yarn-berry-fetcher") {
        return None;
    }
    let tools = attrs.get("nativeBuildInputs").ok()?;
    let major = tools
        .split_ascii_whitespace()
        .filter_map(|path| path.strip_prefix(STORE))
        .filter(|name| check_name(name).is_ok())
        .find_map(|name| {
            let (_, rest) = name.split_once("-yarn-berry-")?;
            rest.split_once("-fetcher").map(|(major, _)| major)
        })?;
    Some(parse(&attrs, &phase, major, method, inputs, input_outputs))
}

fn parse(
    attrs: &Attributes<'_>,
    phase: &str,
    major: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Recipe, String> {
    if method != Method::Nar {
        return Err("fetchYarnBerryDeps requires a recursive output".into());
    }
    if major != "4" {
        return Err(format!("fetchYarnBerryDeps with Yarn {major}"));
    }
    if phase.trim() != BUILD_PHASE {
        return Err("unsupported fetchYarnBerryDeps buildPhase".into());
    }
    for key in ["dontInstall", "dontFixup"] {
        if !attrs.flag(key)? {
            return Err(format!("fetchYarnBerryDeps requires {key}"));
        }
    }
    for key in ["dontBuild", "doCheck", "doInstallCheck", "doDist"] {
        if attrs.flag(key)? {
            return Err(format!("fetchYarnBerryDeps {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        if !attrs.get(key)?.is_empty() {
            return Err(format!("fetchYarnBerryDeps {key} is unsupported"));
        }
    }
    let input = |key: &str| {
        let path = attrs.get(key)?;
        if path.is_empty() {
            return Ok(None);
        }
        let path = match key {
            "src" => source_directory(&path),
            _ => &path,
        };
        source_input(path, inputs, input_outputs)
            .map(Some)
            .ok_or_else(|| format!("fetchYarnBerryDeps requires {key} among the inputs"))
    };
    let (lock, lock_is_file) = match input("yarnLock")? {
        Some(lock) => (lock, true),
        None if attrs.flag("dontUnpack")? => {
            return Err("fetchYarnBerryDeps dontUnpack without yarnLock is unsupported".into());
        }
        None => (
            input("src")?.ok_or("fetchYarnBerryDeps requires src or yarnLock")?,
            false,
        ),
    };
    Ok(Recipe {
        urls: Vec::new(),
        mirrors: None,
        kind: Kind::YarnDeps(YarnDeps {
            lock,
            lock_is_file,
            missing_hashes: input("missingHashes")?,
        }),
        fallback: false,
    })
}

/// Why a lockfile's packages cannot be fetched.
#[derive(Debug, PartialEq, Eq)]
enum LockError {
    Unsupported(String),
    Invalid(String),
}
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};

/// An archive of the offline cache.
#[derive(Debug, PartialEq, Eq)]
struct Package {
    /// `<scope>/<name>` or `<name>`.
    name: String,
    url: String,
    /// File name in the cache.
    archive: String,
    /// The SHA-512 of the archive.
    checksum: [u8; 64],
}

/// The registry packages of a `yarn.lock`, whose missing checksums are in
/// `missing`, sorted by the file name of their archive.
fn packages(
    lock: &Yaml,
    missing: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Package>, LockError> {
    let entries = lock.map().ok_or_else(|| BadLock("not a mapping".into()))?;
    let key = entries
        .get("__metadata")
        .and_then(|metadata| metadata.get("cacheKey"))
        .and_then(Yaml::text)
        .ok_or_else(|| UnsupportedLock("has no cacheKey".into()))?;
    if key != CACHE_KEY {
        return Err(UnsupportedLock(format!("has cacheKey {key}")));
    }
    let mut packages = BTreeMap::new();
    for (descriptor, entry) in entries {
        if descriptor == "__metadata" {
            continue;
        }
        let resolution = entry
            .get("resolution")
            .and_then(Yaml::text)
            .ok_or_else(|| BadLock(format!("{}: no resolution", redact::named(descriptor))))?;
        // A scope begins with the same character.
        let (name, reference) = resolution
            .get(1..)
            .and_then(|rest| rest.find('@'))
            .map(|at| (&resolution[..at + 1], &resolution[at + 2..]))
            .filter(|(name, _)| is_package_name(name))
            .ok_or_else(|| {
                BadLock(format!(
                    "{}: resolution {:?}",
                    redact::named(descriptor),
                    redact::named(resolution)
                ))
            })?;
        let version = match reference.split_once(':') {
            // Projects are not in the cache, and Yarn patches packages again.
            Some(("workspace" | "patch", _)) => continue,
            Some(("npm", version)) => version,
            _ => {
                return Err(UnsupportedLock(format!(
                    "has a dependency {} from no registry",
                    redact::named(resolution)
                )));
            }
        };
        if !version.starts_with(|c: char| c.is_ascii_digit())
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return Err(UnsupportedLock(format!(
                "has a dependency {}",
                redact::named(resolution)
            )));
        }
        let (digest, in_lock) = match entry.get("checksum").map(Yaml::text) {
            Some(checksum) => {
                let digest = checksum
                    .and_then(|text| text.strip_prefix(CACHE_KEY)?.strip_prefix('/'))
                    .ok_or_else(|| {
                        UnsupportedLock(format!("has a checksum of {}", redact::named(resolution)))
                    })?;
                (digest, true)
            }
            None => {
                let digest = missing.get(resolution).ok_or_else(|| {
                    BadLock(format!(
                        "{}: no checksum, and none in {MISSING_HASHES}",
                        redact::named(resolution)
                    ))
                })?;
                (digest.as_str(), false)
            }
        };
        let checksum = hex::decode(digest)
            .ok()
            .and_then(|digest| digest.try_into().ok())
            .ok_or_else(|| {
                BadLock(format!(
                    "{}: checksum {digest:?}",
                    redact::named(resolution)
                ))
            })?;
        let suffix = if in_lock { &digest[..10] } else { CACHE_KEY };
        let archive = format!("{}-{suffix}.zip", slug(name, reference, version));
        let file = name.rsplit('/').next().unwrap_or_default();
        let url = format!("{REGISTRY}{name}/-/{file}-{version}.tgz");
        if !normal_url(&url) {
            return Err(UnsupportedLock(format!(
                "has an unsupported URL for {}: {url:?}",
                redact::named(resolution)
            )));
        }
        let package = Package {
            name: name.to_owned(),
            url,
            archive: archive.clone(),
            checksum,
        };
        if packages
            .insert(archive, package)
            .is_some_and(|other| other.checksum != checksum)
        {
            return Err(BadLock(format!(
                "{}: conflicting checksums",
                redact::named(resolution)
            )));
        }
    }
    Ok(packages)
}

/// Yarn's file name of a package, without its checksum.
fn slug(name: &str, reference: &str, version: &str) -> String {
    let (scope, name) = name
        .strip_prefix('@')
        .and_then(|name| name.split_once('/'))
        .map_or((None, name), |(scope, name)| (Some(scope), name));
    let ident = hex::encode(Sha512::digest(format!(
        "{}{name}",
        scope.unwrap_or_default()
    )));
    let locator = hex::encode(Sha512::digest(format!("{ident}{reference}")));
    let scope = scope.map(|scope| format!("@{scope}-")).unwrap_or_default();
    format!("{scope}{name}-npm-{version}-{}", &locator[..10])
}

/// Realize a `fetchYarnBerryDeps` directory at `out_path`.
pub(super) fn realize(
    drv: &str,
    deps: &YarnDeps,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let unsupported = |reason: String| {
        Unsupported(format!(
            "fixed-output derivation {drv}: fetchYarnBerryDeps {reason}"
        ))
    };
    let bound = |input: &SourceInput| {
        pool.get(&input.name)
            .map(|object| object.path.clone())
            .ok_or_else(|| {
                Invalid(format!(
                    "missing yarn-berry-deps input {STORE}{}",
                    input.name
                ))
            })
    };
    let read_input = |input: &SourceInput| {
        read_file(&bound(input)?, &input.name, drv)?
            .ok_or_else(|| failed(format!("{} does not exist", input.name)))
    };
    let lock_text = if deps.lock_is_file {
        read_input(&deps.lock)?
    } else {
        let src = bound(&deps.lock)?;
        if !fs::symlink_metadata(&src)?.is_dir() {
            return Err(unsupported("requires a directory src".into()));
        }
        read_lock(&src, &[YARN_LOCK], drv)?
    };
    let missing_text = deps.missing_hashes.as_ref().map(read_input).transpose()?;
    let missing = match &missing_text {
        Some(text) => serde_json::from_slice(text)
            .map_err(|err| failed(format!("invalid {MISSING_HASHES}: {err}")))?,
        None => BTreeMap::new(),
    };
    let bad_lock = |reason: String| failed(format!("invalid {YARN_LOCK}: {reason}"));
    let lock = std::str::from_utf8(&lock_text).map_err(|_| bad_lock("not UTF-8".into()))?;
    let lock = Yaml::parse(lock).map_err(|reason| match reason.as_str() {
        TOO_MANY_FLOWS => unsupported(format!("lockfile {reason}")),
        _ => bad_lock(reason),
    })?;
    let packages = packages(&lock, &missing).map_err(|error| match error {
        UnsupportedLock(reason) => unsupported(format!("lockfile {reason}")),
        BadLock(reason) => bad_lock(reason),
    })?;
    if packages.len() > MAX_PACKAGES {
        return Err(failed(format!(
            "{YARN_LOCK} exceeds {MAX_PACKAGES} packages"
        )));
    }

    fs::create_dir(out_path)?;
    write_file(&out_path.join(YARN_LOCK), &lock_text)?;
    if let Some(text) = &missing_text {
        write_file(&out_path.join(MISSING_HASHES), text)?;
    }
    let cache = out_path.join("cache");
    fs::create_dir(&cache)?;
    // Beside the output. The caller removes both on failure.
    let scratch = out_path.with_file_name(".yarn-deps");
    fs::create_dir(&scratch)?;
    let (tarball, tar) = (scratch.join("tarball"), scratch.join("tar"));
    let mut downloaded = 0;
    let mut unpacked = 0;
    for package in packages.values() {
        let url = &package.url;
        let mut body = upstream
            .get(url)
            .map_err(|source| BuildError::fetch(url, source))?;
        let mut file = fs::File::create(&tarball)?;
        let limit = MAX_TARBALL.min(MAX_DOWNLOADS - downloaded);
        let size = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
        drop(file);
        if size > limit {
            return Err(failed(format!(
                "{} exceeds the download size limit",
                redact::url(url)
            )));
        }
        downloaded += size;
        let path = cache.join(&package.archive);
        unpacked += convert(
            &tarball,
            &tar,
            &format!("node_modules/{}", package.name),
            &path,
            MAX_UNPACKED - unpacked,
        )
        .map_err(|err| match err.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                failed(format!("{url}: {err}"))
            }
            _ => err.into(),
        })?;
        if !Integrity::Sha512(package.checksum).matches(&mut fs::File::open(&path)?)? {
            return Err(failed(format!(
                "{url}: its archive {} does not match its checksum {}",
                package.archive,
                hex::encode(package.checksum)
            )));
        }
    }
    fs::remove_dir_all(&scratch)?;
    Ok(())
}

/// Write the ZIP archive Yarn makes of `tarball`, with its files in `root`, and
/// return the size of it or of the tar archive in it, whichever is larger. More
/// than `limit` is an error. `tar` is overwritten.
fn convert(tarball: &Path, tar: &Path, root: &str, archive: &Path, limit: u64) -> io::Result<u64> {
    let size = decompress(tarball, tar, limit)?;
    let mut tar = fs::File::open(tar)?;
    let mut entries = Entries::default();
    let mut buffer = [0; 1 << 16];
    let mut contents = tar.try_clone()?;
    let rules = TarRules {
        refused: &["path", "linkpath", "size"],
        directories: true,
        keep_extensions: true,
    };
    walk_tar(
        &mut tar,
        size,
        rules,
        |_| true,
        |member| {
            let name = match &member.extended_name {
                Some(name) => package_path(root, name),
                None => match member.header_name()? {
                    ("", name) => package_path(root, name),
                    (prefix, name) => package_path(root, &format!("{prefix}/{name}")),
                },
            };
            let Some(name) = name else {
                return Ok(());
            };
            entries.charge(&name)?;
            let (parent, _) = name.rsplit_once('/').unwrap_or_default();
            match member.kind {
                TarKind::HardLink => {}
                TarKind::Directory => entries.directory(&name)?,
                TarKind::Symlink => {
                    entries.directory(parent)?;
                    let link = member.link()?;
                    entries.charge(link)?;
                    let mut crc = flate2::Crc::new();
                    crc.update(link.as_bytes());
                    entries.insert(Entry {
                        name,
                        mode: 0o120_777,
                        crc: crc.sum(),
                        data: Data::Inline(link.to_owned()),
                    })?;
                }
                TarKind::File => {
                    entries.directory(parent)?;
                    let mut crc = flate2::Crc::new();
                    contents.seek(SeekFrom::Start(member.offset))?;
                    let mut left = (&mut contents).take(member.size);
                    loop {
                        let read = left.read(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        crc.update(&buffer[..read]);
                    }
                    let executable = if member.mode()? & 0o111 == 0 {
                        0
                    } else {
                        0o111
                    };
                    entries.insert(Entry {
                        name,
                        mode: 0o100_644 | executable,
                        crc: crc.sum(),
                        data: Data::Tar {
                            offset: member.offset,
                            size: member.size,
                        },
                    })?;
                }
            }
            Ok(())
        },
    )?;
    // It has names twice, and directories that the tar archive leaves out.
    let mut out = BufWriter::new(fs::File::create_new(archive)?);
    entries.write(&mut tar, &mut out)?;
    let out = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    let size = size.max(out.metadata()?.len());
    if size > limit {
        return Err(invalid("exceeds the unpacked size limit"));
    }
    out.sync_all()?;
    set_mode(archive, 0o444)?;
    Ok(size)
}

/// Where Yarn puts a tar archive's entry. It leaves out what is not in the first
/// directory of the archive.
fn package_path(root: &str, name: &str) -> Option<String> {
    if name.starts_with('/') || name.split('/').any(|part| part == "..") {
        return None;
    }
    let mut parts = name
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .skip(1)
        .peekable();
    parts.peek()?;
    let mut path = root.to_owned();
    for part in parts {
        path.push('/');
        path.push_str(part);
    }
    Some(path)
}

/// An entry of a ZIP archive, all of them stored without compression.
struct Entry {
    /// Ends with a slash for a directory.
    name: String,
    mode: u32,
    crc: u32,
    data: Data,
}

enum Data {
    /// Contents in the tar archive.
    Tar {
        offset: u64,
        size: u64,
    },
    Inline(String),
}

/// The entries of a ZIP archive in order. The first one with a name is kept, as
/// nixpkgs' fetcher does. Yarn itself keeps the last, so only a checksum from
/// `missingHashes` can match the archive of a package that repeats a name.
#[derive(Default)]
struct Entries {
    list: Vec<Entry>,
    names: BTreeSet<String>,
    /// The length of the names and link targets so far.
    text: usize,
}

fn too_large() -> io::Error {
    invalid("too large for a ZIP archive without extensions")
}

impl Entries {
    /// Count a name or a link target of the package, or fail if they are too long
    /// together. The format has a limit for one name too, which [Self::write]
    /// checks. A link target is an entry's contents.
    fn charge(&mut self, text: &str) -> io::Result<()> {
        self.text += text.len();
        if self.text > MAX_NAMES {
            return Err(invalid("names in the archive exceed 32 MiB"));
        }
        Ok(())
    }

    fn insert(&mut self, entry: Entry) -> io::Result<()> {
        if self.names.contains(&entry.name) {
            return Ok(());
        }
        if self.list.len() == MAX_ENTRIES {
            return Err(too_large());
        }
        self.names.insert(entry.name.clone());
        self.list.push(entry);
        Ok(())
    }

    /// Add a directory after the ones it is in, unless they are there.
    fn directory(&mut self, path: &str) -> io::Result<()> {
        if path.split('/').count() > MAX_DEPTH {
            return Err(invalid(format!("more than {MAX_DEPTH} nested directories")));
        }
        // One that is there has all the ones it is in, so begin with the last.
        let mut missing = Vec::new();
        let mut parent = Some(path);
        while let Some(path) = parent {
            let name = format!("{path}/");
            if self.names.contains(&name) {
                break;
            }
            self.charge(&name)?;
            missing.push(name);
            parent = path.rsplit_once('/').map(|(parent, _)| parent);
        }
        for name in missing.into_iter().rev() {
            self.insert(Entry {
                name,
                mode: 0o040_755,
                crc: 0,
                data: Data::Inline(String::new()),
            })?;
        }
        Ok(())
    }

    /// Write the archive as libzip does for Yarn, which sets every time to
    /// 1984-06-22 21:50.
    fn write(&self, tar: &mut fs::File, out: &mut impl Write) -> io::Result<()> {
        let count = u16::try_from(self.list.len()).map_err(|_| too_large())?;
        let mut directory = Vec::new();
        let mut offset = 0u64;
        for entry in &self.list {
            let size = match &entry.data {
                Data::Tar { size, .. } => *size,
                Data::Inline(text) => text.len() as u64,
            };
            let start = u32::try_from(offset).map_err(|_| too_large())?;
            let size32 = u32::try_from(size)
                .ok()
                .filter(|size| *size < u32::MAX)
                .ok_or_else(too_large)?;
            let name_len = u16::try_from(entry.name.len()).map_err(|_| too_large())?;
            let needed: u16 = if entry.name.ends_with('/') { 20 } else { 10 };
            let flags: u16 = if entry.name.is_ascii() { 0 } else { 0x800 };
            // The fields that both headers have.
            let mut fields = Vec::new();
            for field in [needed, flags, 0, 21 << 11 | 50 << 5, 4 << 9 | 6 << 5 | 22] {
                fields.extend(field.to_le_bytes());
            }
            for field in [entry.crc, size32, size32] {
                fields.extend(field.to_le_bytes());
            }
            fields.extend(name_len.to_le_bytes());
            fields.extend([0; 2]);

            out.write_all(b"PK\x03\x04")?;
            out.write_all(&fields)?;
            out.write_all(entry.name.as_bytes())?;
            match &entry.data {
                Data::Tar { offset, size } => {
                    tar.seek(SeekFrom::Start(*offset))?;
                    if io::copy(&mut (&mut *tar).take(*size), out)? != *size {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
                Data::Inline(text) => out.write_all(text.as_bytes())?,
            }
            offset += 4 + fields.len() as u64 + entry.name.len() as u64 + size;

            // Made by version 6.3 on Unix.
            directory.extend(b"PK\x01\x02\x3f\x03");
            directory.extend(&fields);
            // No comment, first disk, no internal attributes.
            directory.extend([0; 6]);
            directory.extend((entry.mode << 16).to_le_bytes());
            directory.extend(start.to_le_bytes());
            directory.extend(entry.name.as_bytes());
        }
        let start = u32::try_from(offset)
            .ok()
            .filter(|start| *start < u32::MAX)
            .ok_or_else(too_large)?;
        let len = u32::try_from(directory.len()).map_err(|_| too_large())?;
        out.write_all(&directory)?;
        out.write_all(b"PK\x05\x06\0\0\0\0")?;
        out.write_all(&count.to_le_bytes())?;
        out.write_all(&count.to_le_bytes())?;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(&start.to_le_bytes())?;
        out.write_all(&[0; 2])
    }
}

#[cfg(test)]
mod tests {
    use super::super::tar::tests::{Raw, archive, pax};
    use super::*;

    /// The size of the ZIP archive Yarn makes of a tar archive.
    fn convert_members(members: &[Raw<'_>]) -> io::Result<u64> {
        Ok(convert_archive(&archive(members))?.len() as u64)
    }

    /// The ZIP archive Yarn makes of a tar archive.
    fn convert_archive(tar: &[u8]) -> io::Result<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::write(path("tarball"), tar).unwrap();
        convert(
            &path("tarball"),
            &path("tar"),
            "node_modules/x",
            &path("zip"),
            MAX_UNPACKED,
        )?;
        fs::read(path("zip"))
    }

    #[test]
    fn a_file_with_a_trailing_slash_is_a_directory_without_contents() {
        let file: Raw<'_> = (b"package/file", b"644", b"", b'0', b"a");
        let directory: Raw<'_> = (b"package/dir", b"755", b"", b'5', b"");
        let expected = convert_archive(&archive(&[directory, file])).unwrap();
        let name = pax("path", "package/dir/");
        for members in [
            &[(&b"package/dir/"[..], &b"644"[..], &b""[..], b'0', &b""[..])][..],
            &[
                (b"pax", b"644", b"", b'x', &name),
                (b"package/x", b"644", b"", b'0', b""),
            ],
        ] {
            let converted = convert_archive(&archive(&[members, &[file]].concat()));
            assert!(converted.unwrap() == expected);
        }
        // The size in the header does not hide what follows.
        let next = archive(&[file]);
        let next = &next[..next.len() - 1024];
        for (name, kind) in [(&b"package/dir"[..], b'5'), (b"package/dir/", b'0')] {
            let converted = convert_archive(&archive(&[(name, b"755", b"", kind, next)]));
            assert!(converted.unwrap() == expected);
        }

        // Neither the header's name nor a link's counts.
        let name = pax("path", "package/dir");
        let plain = archive(&[(b"package/dir", b"644", b"", b'0', b"b"), file]);
        let extended = archive(&[
            (b"pax", b"644", b"", b'x', &name),
            (b"package/x/", b"644", b"", b'0', b"b"),
            (b"package/link/", b"644", b"", b'1', b""),
            file,
        ]);
        assert!(convert_archive(&extended).unwrap() == convert_archive(&plain).unwrap());
    }

    #[test]
    fn bounds_the_directories_of_a_package() {
        let convert_names = |names: &[String]| {
            let names: Vec<_> = names.iter().map(|name| pax("path", name)).collect();
            let mut members: Vec<Raw<'_>> = Vec::new();
            for name in &names {
                members.push((b"pax", b"0", b"", b'x', name));
                members.push((b"file", b"0", b"", b'0', b""));
            }
            convert_members(&members)
        };
        // `node_modules/x` counts too.
        let nested = |depth| format!("package/{}file", "d/".repeat(depth - 2));
        convert_names(&[nested(MAX_DEPTH)]).unwrap();
        let error = convert_names(&[nested(MAX_DEPTH + 1)]).unwrap_err();
        assert_eq!(error.to_string(), "more than 256 nested directories");

        // The parents of each file have names of 8 MiB together.
        let parents = format!("/{}", "d".repeat(250)).repeat(250);
        let long = |first: char| format!("package/{first}{parents}/file");
        convert_names(&['a', 'b', 'c'].map(long)).unwrap();
        let error = convert_names(&['a', 'b', 'c', 'd', 'e'].map(long)).unwrap_err();
        assert_eq!(error.to_string(), "names in the archive exceed 32 MiB");
    }

    #[test]
    fn charges_an_archive_larger_than_its_tarball() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        // One file in 200 directories, which are entries of their own.
        let name = pax("path", &format!("package/{}file", "directory/".repeat(200)));
        let members: [Raw<'_>; 2] = [
            (b"pax", b"0", b"", b'x', &name),
            (b"file", b"0", b"", b'0', b""),
        ];
        fs::write(path("tarball"), archive(&members)).unwrap();
        let convert = |zip: &str, limit| {
            let [tarball, tar, zip] = ["tarball", "tar", zip].map(path);
            convert(&tarball, &tar, "node_modules/x", &zip, limit)
        };
        let size = convert("a", MAX_UNPACKED).unwrap();
        assert_eq!(size, fs::metadata(path("a")).unwrap().len());
        assert!(size > 10 * fs::metadata(path("tar")).unwrap().len());
        convert("b", size).unwrap();
        let error = convert("c", size - 1).unwrap_err();
        assert_eq!(error.to_string(), "exceeds the unpacked size limit");
    }

    #[test]
    fn limits_a_name_but_not_a_link_target_to_64_kib() {
        let long = "d/".repeat(100) + &"n".repeat(1 << 16);
        let target = pax("linkpath", &long);
        let link: Raw<'_> = (b"package/link", b"777", b"", b'2', b"");
        let size = convert_members(&[(b"pax", b"0", b"", b'x', &target), link]).unwrap();
        assert!(size > long.len() as u64);

        let name = pax("path", &format!("package/{long}"));
        let file: Raw<'_> = (b"file", b"0", b"", b'0', b"");
        let error = convert_members(&[(b"pax", b"0", b"", b'x', &name), file]).unwrap_err();
        assert_eq!(error.to_string(), too_large().to_string());
    }

    /// Yarn 4.0.0, 4.9.2 and 4.12.0 give the members of such archives these names
    /// and targets.
    #[test]
    fn an_extension_counts_for_the_next_member() {
        let (pax_name, pax_link) = (pax("path", "package/pax"), pax("linkpath", "pax"));
        let (comment, size) = (pax("comment", "text"), pax("size", "0"));
        let name: Raw<'_> = (b"long", b"0", b"", b'L', b"package/long\0");
        let target: Raw<'_> = (b"long", b"0", b"", b'K', b"long\0");
        let pax_name: Raw<'_> = (b"pax", b"0", b"", b'x', &pax_name);
        let pax_link: Raw<'_> = (b"pax", b"0", b"", b'x', &pax_link);
        let comment: Raw<'_> = (b"pax", b"0", b"", b'x', &comment);
        let global: Raw<'_> = (comment.0, comment.1, comment.2, b'g', comment.4);
        let link: Raw<'_> = (b"package/x", b"777", b"x", b'2', b"");
        // Nothing is left of an extension for this one.
        let last: Raw<'_> = (b"package/z", b"777", b"z", b'2', b"");
        for (extensions, expected_name, expected_target) in [
            (&[name, target][..], &b"package/long"[..], &b"long"[..]),
            (&[target, name], b"package/long", b"long"),
            (&[pax_name, target], b"package/pax", b"long"),
            (&[target, pax_name], b"package/pax", b"long"),
            (&[name, pax_link], b"package/long", b"pax"),
            (&[pax_link, name], b"package/long", b"pax"),
            (&[name, pax_name], b"package/pax", b"x"),
            (&[pax_name, name], b"package/long", b"x"),
            (&[target, pax_link], b"package/x", b"pax"),
            (&[pax_link, target], b"package/x", b"long"),
            (&[name, comment, global], b"package/long", b"x"),
            (&[pax_name, comment, global], b"package/pax", b"x"),
        ] {
            let members = [extensions, &[link, last]].concat();
            let expected: Raw<'_> = (expected_name, b"777", expected_target, b'2', b"");
            assert!(
                convert_archive(&archive(&members)).unwrap()
                    == convert_archive(&archive(&[expected, last])).unwrap(),
                "{}",
                String::from_utf8_lossy(expected_name)
            );
        }

        // Yarn would use the size for both headers.
        let error = convert_members(&[(b"pax", b"0", b"", b'x', &size), name, link]).unwrap_err();
        assert_eq!(error.to_string(), "a tar extension follows a pax size");
    }

    #[test]
    fn reads_only_the_header_fields_it_uses() {
        convert_members(&[
            (b"package/dir", b"rwx", b"\xff", b'5', b""),
            (b"package/hard", b"rwx", b"\xff", b'1', b""),
            (b"package/file", b"644", b"\xff", b'0', b"a"),
            (b"package/link", b"rwx", b"file", b'2', b""),
        ])
        .unwrap();
        for (member, reason) in [
            (
                (&b"package/file"[..], &b"rwx"[..], &b""[..], b'0', &b"a"[..]),
                "invalid number in a tar header",
            ),
            (
                (b"package/link", b"777", b"\xff", b'2', b""),
                "tar entry name is not UTF-8",
            ),
            (
                (b"pax", b"644", b"", b'g', &pax("linkpath", "file")),
                "unexpected global pax record",
            ),
        ] {
            assert_eq!(convert_members(&[member]).unwrap_err().to_string(), reason);
        }
    }
}
