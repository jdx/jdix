//! [Nix Archive format](https://nix.dev/manual/nix/latest/protocols/nix-archive)
use super::{HashSet, PREFIX, Stage, invalid};
use crate::nar::{self, MAGIC, MAX_DEPTH, MAX_NODES, Sink, padding, write_string as string};
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// Normalize the metadata omitted by the NAR that builders can observe.
const STORE_MTIME: Timespec = Timespec {
    tv_sec: 1,
    tv_nsec: 0,
};

pub(super) fn normalize_mtime(path: &Path) -> io::Result<()> {
    utimensat(
        CWD,
        path,
        &Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: STORE_MTIME,
        },
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(io::Error::from)
}

// Nothing here or in re-encoding follows a verbatim link. Interior links keep
// any non-empty target; root links are checked by [Links::verbatim_root].
fn verbatim(target: &Path) -> io::Result<PathBuf> {
    if target.as_os_str().is_empty() {
        return Err(invalid("invalid symlink"));
    }
    Ok(target.to_owned())
}

/// Any other link below an object's root: one that stays inside the object, or
/// one of the few NixOS makes to a file of the system, which is kept as signed
/// and never followed. From a private store, the relative one that systemd has
/// leads to some other file until relocation writes the absolute target.
fn check_link(target: &[u8], depth: usize) -> io::Result<()> {
    if jdix_core::is_system_link_at(target, depth) {
        return Ok(());
    }
    nar::check_link(target, depth)
}

fn check_dependency_syntax(path: &str, allow_whole: bool) -> io::Result<(&str, Option<&str>)> {
    let (name, suffix) = match path.split_once('/') {
        Some((name, suffix)) => (name, Some(suffix)),
        None if allow_whole && !path.is_empty() => (path, None),
        None => return Err(invalid("missing dependency file")),
    };
    if let Some(suffix) = suffix {
        // Interior "." components are inert after checking the preceding
        // directory. Keep their exact spelling for signed NAR re-encoding.
        if suffix.ends_with("/.") || suffix == "." {
            return Err(invalid("invalid dependency leaf"));
        }
        if suffix.split('/').any(|c| matches!(c, "" | "..")) {
            return Err(invalid("invalid dependency directory"));
        }
    }
    Ok((name, suffix))
}

/// Whether `path` is a symlink whose target is an absolute `/nix/store/<dep>`
/// or `/nix/store/<dep>/<suffix>` link, as a local build output writes.
pub(crate) fn is_local_root_link(path: &Path) -> io::Result<bool> {
    let target = fs::read_link(path)?;
    Ok(target
        .to_str()
        .and_then(|s| s.strip_prefix(PREFIX))
        .and_then(|rest| check_dependency_syntax(rest, true).ok())
        .is_some_and(|(name, _)| crate::metadata::path_hash(&format!("{PREFIX}{name}")).is_some()))
}

/// Whether `path` is a symlink whose target has a valid store root link form,
/// either relative to the store (`<dep>[/<suffix>]`, as [super::Client::install]
/// writes) or verbatim (`/nix/store/<dep>[/<suffix>]`).
pub(crate) fn is_store_root_link(path: &Path) -> io::Result<bool> {
    let target = fs::read_link(path)?;
    let Some(raw) = target.to_str() else {
        return Ok(false);
    };
    let rest = raw.strip_prefix(PREFIX).unwrap_or(raw);
    Ok(check_dependency_syntax(rest, true)
        .ok()
        .is_some_and(|(name, _)| crate::metadata::path_hash(&format!("{PREFIX}{name}")).is_some()))
}

/// Starts a relative link that the NAR spells with exactly enough parents to
/// reach the store directory. It resolves the same, and an absolute link's
/// private form starts with `../` instead.
const SIBLING: &str = "./";

#[derive(Clone)]
pub(super) struct Links<'a> {
    pub store: &'a Path,
    pub dependencies: HashSet<&'a str>,
    /// Keep every target exactly as signed, without checking or following it.
    pub verbatim: bool,
    /// Require a root symlink's `/nix/store/<dep>` target to be in `dependencies`.
    pub check_root_reference: bool,
    /// The object's fingerprint already matched ([super::fingerprint::matched]).
    pub fingerprinted: bool,
    /// Collect each path linked inside a dependency, relative to the store,
    /// instead of looking at it. An object staged beside its dependencies
    /// cannot see them yet: [Links::check_deferred] must pass once they are
    /// published and before the object is.
    pub deferred: Option<&'a Mutex<BTreeSet<String>>>,
}

impl Links<'_> {
    fn verbatim_root(&self, target: &Path) -> io::Result<PathBuf> {
        let path = target
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX))
            .ok_or_else(|| invalid("invalid symlink"))?;
        let (name, _) = check_dependency_syntax(path, true)?;
        if self.check_root_reference {
            if !self.dependencies.contains(name) {
                return Err(invalid("unverified symlink dependency"));
            }
        } else if crate::metadata::path_hash(&format!("{PREFIX}{name}")).is_none() {
            return Err(invalid("invalid symlink"));
        }
        Ok(target.to_owned())
    }

    /// Check the links an object collected in [Links::deferred].
    pub(super) fn check_deferred(&self, paths: &BTreeSet<String>) -> io::Result<()> {
        // Whether each link may name a whole dependency was settled when it
        // was collected.
        paths
            .iter()
            .try_for_each(|path| self.check_dependency(path, true))
    }

    fn check_dependency(&self, path: &str, allow_whole: bool) -> io::Result<()> {
        const MAX_ROOT_HOPS: usize = 16;

        let (name, suffix) = check_dependency_syntax(path, allow_whole)?;
        if !self.dependencies.contains(name) {
            return Err(invalid("unverified symlink dependency"));
        }
        if let Some(deferred) = self.deferred {
            let mut deferred = deferred.lock().unwrap_or_else(|e| e.into_inner());
            if !deferred.contains(path) {
                deferred.insert(path.to_owned());
            }
            return Ok(());
        }
        let mut local = self.store.join(name);
        let mut tail: Vec<String> = suffix
            .map(|s| s.split('/').map(str::to_owned).collect())
            .unwrap_or_default();
        // A dependency's own root may be a verified store symlink (`<dep>` or
        // `<dep>/<suffix>`). Resolve bounded root-symlink hops before checking
        // directory components and the leaf target.
        for _ in 0..MAX_ROOT_HOPS {
            if !local.symlink_metadata()?.is_symlink() {
                break;
            }
            let target = fs::read_link(&local)?;
            let raw = target
                .to_str()
                .ok_or_else(|| invalid("unsupported dependency symlink target"))?;
            let (next_name, next_suffix) = check_dependency_syntax(raw, true)?;
            if crate::metadata::path_hash(&format!("{PREFIX}{next_name}")).is_none() {
                return Err(invalid("unsupported dependency symlink target"));
            }
            local = self.store.join(next_name);
            if let Some(next_suffix) = next_suffix {
                let mut combined: Vec<String> = next_suffix.split('/').map(str::to_owned).collect();
                combined.extend(tail);
                tail = combined;
            }
        }
        if local.symlink_metadata()?.is_symlink() {
            return Err(invalid("unsupported dependency symlink target"));
        }
        for component in &tail {
            if !local.symlink_metadata()?.is_dir() {
                return Err(invalid("invalid dependency directory"));
            }
            local.push(component);
        }
        let meta = local.symlink_metadata()?;
        if meta.is_file() || meta.is_dir() {
            return Ok(());
        }
        // Library aliases such as libdl.so -> libdl.so.2 may name a
        // regular sibling. Never follow an arbitrary link or a chain.
        if meta.is_symlink() {
            let alias = fs::read_link(&local)?;
            if alias.file_name() == Some(alias.as_os_str())
                && local.with_file_name(alias).symlink_metadata()?.is_file()
            {
                return Ok(());
            }
        }
        Err(invalid("unsupported dependency symlink target"))
    }

    fn local(&self, target: &Path, depth: usize) -> io::Result<PathBuf> {
        if self.verbatim {
            if depth == 0 {
                return self.verbatim_root(target);
            }
            return verbatim(target);
        }
        if depth == 0 {
            let path = target
                .to_str()
                .and_then(|s| s.strip_prefix(PREFIX))
                .ok_or_else(|| invalid("invalid symlink"))?;
            self.check_dependency(path, true)?;
            return Ok(path.into());
        }
        if let Some(path) = target.to_str().and_then(|s| s.strip_prefix(PREFIX)) {
            self.check_dependency(path, false)?;
            return Ok(format!("{}{path}", "../".repeat(depth)).into());
        }
        let raw = target.as_os_str().as_bytes();
        if let Some(offset) = nar::sibling(raw, depth) {
            self.check_sibling(&raw[offset..])?;
            let mut local = std::ffi::OsString::from(SIBLING);
            local.push(target);
            return Ok(local.into());
        }
        check_link(raw, depth)?;
        Ok(target.to_owned())
    }

    /// A relative link into another object is as safe as the absolute link
    /// to the same file, so it gets the same check. On disk it is spelled
    /// [SIBLING] followed by its target, which keeps it apart from an
    /// absolute link's exact `../` form when encoding the object again.
    fn check_sibling(&self, path: &[u8]) -> io::Result<()> {
        let path = std::str::from_utf8(path).map_err(|_| invalid("invalid sibling symlink"))?;
        self.check_dependency(path, false)
    }

    // Exactly depth parents reaches the private store. Ordinary relative
    // links permit at most depth - 1, and links into another object start
    // with [SIBLING], so these representations are disjoint. At depth 0,
    // only an absolute dependency link is permitted, stored without parents.
    fn upstream(&self, target: &Path, depth: usize) -> io::Result<PathBuf> {
        if self.verbatim {
            if depth == 0 {
                return self.verbatim_root(target);
            }
            return verbatim(target);
        }
        if depth == 0 {
            let path = target.to_str().ok_or_else(|| invalid("invalid symlink"))?;
            self.check_dependency(path, true)?;
            return Ok(format!("{PREFIX}{path}").into());
        }
        let raw = target.as_os_str().as_bytes();
        // One of them climbs past the store, which no dependency link does.
        if jdix_core::is_system_link_at(raw, depth) {
            return Ok(target.to_owned());
        }
        if let Some(path) = target
            .to_str()
            .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            self.check_dependency(path, false)?;
            return Ok(format!("{PREFIX}{path}").into());
        }
        if let Some(signed) = raw.strip_prefix(SIBLING.as_bytes())
            && let Some(offset) = nar::sibling(signed, depth)
        {
            self.check_sibling(&signed[offset..])?;
            return Ok(Path::new(OsStr::from_bytes(signed)).to_owned());
        }
        check_link(raw, depth)?;
        Ok(target.to_owned())
    }
}

const FILE_ROOT: &str = "file";
pub(super) const FILE_SUFFIX_LEN: usize = 1 + FILE_ROOT.len();

pub(super) fn extract(
    input: impl Read,
    links: &Links,
    basename_len: usize,
    directories: &mut Vec<PathBuf>,
    batched: bool,
) -> io::Result<(Stage, PathBuf)> {
    let extracted = nar::decode(input, |root| {
        // Match final path lengths even while staging. Directory roots fill
        // the stage itself. File and symlink roots require one extra path component.
        let suffix = match root {
            nar::Root::File | nar::Root::Symlink => FILE_SUFFIX_LEN,
            nar::Root::Directory => 0,
        };
        let stage = Stage::new(links.store, basename_len - suffix)?;
        let tree = match root {
            nar::Root::File | nar::Root::Symlink => stage.dir.path().join(FILE_ROOT),
            nar::Root::Directory => stage.dir.path().to_owned(),
        };
        Ok(Extraction {
            stage,
            tree,
            directories,
            links,
            batched,
        })
    })?;
    Ok((extracted.stage, extracted.tree))
}

struct Extraction<'a> {
    links: &'a Links<'a>,
    stage: Stage,
    tree: PathBuf,
    directories: &'a mut Vec<PathBuf>,
    // The publisher syncs the whole object at once.
    batched: bool,
}

impl Extraction<'_> {
    fn path(&self, relative: &[u8]) -> PathBuf {
        if relative.is_empty() {
            self.tree.clone()
        } else {
            self.tree.join(OsStr::from_bytes(relative))
        }
    }
}

impl<R: Read> Sink<R> for Extraction<'_> {
    fn directory(&mut self, path: &[u8]) -> io::Result<()> {
        if !path.is_empty() {
            fs::create_dir(self.path(path))?;
        }
        Ok(())
    }

    fn end_directory(&mut self, path: &[u8]) {
        self.directories.push(self.path(path));
    }

    fn file(&mut self, path: &[u8], executable: bool, input: &mut R, len: u64) -> io::Result<()> {
        let path = self.path(path);
        let mut file = File::create_new(&path)?;
        if io::copy(&mut input.take(len), &mut file)? != len {
            return Err(invalid("truncated NAR file"));
        }
        let mode = if executable { 0o555 } else { 0o444 };
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        normalize_mtime(&path)?;
        if self.batched {
            return Ok(());
        }
        sync_file(&file)
    }

    fn symlink(&mut self, path: &[u8], target: Vec<u8>, depth: usize, _: &R) -> io::Result<()> {
        let target = Path::new(OsStr::from_bytes(&target));
        let path = self.path(path);
        symlink(self.links.local(target, depth)?, &path)?;
        normalize_mtime(&path)
    }
}

// Another user could change a tree they own after it is verified, so every
// node must belong to the current user. Kind PermissionDenied, never the
// InvalidData of damage, so repair leaves the tree alone.
fn check_owner(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.uid() == rustix::process::geteuid().as_raw() {
        return Ok(());
    }
    Err(super::owner::foreign(path))
}

// On macOS sync_all requests F_FULLFSYNC, a flush of the whole device
// cache for every file. Hand the file to the device and let the publisher
// flush the cache once for the object.
#[cfg(target_os = "macos")]
fn sync_file(file: &File) -> io::Result<()> {
    Ok(rustix::io::retry_on_intr(|| rustix::fs::fsync(file))?)
}

#[cfg(not(target_os = "macos"))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

// Check only the root node as [encode] would: owner, sealed mode, store
// timestamp and type.
pub(super) fn check_root(path: &Path, shared: bool) -> io::Result<()> {
    jdix_core::sealed::wait_until_sealed(path);
    let meta = path.symlink_metadata()?;
    check_owner(path, &meta)?;
    let mode = meta.mode() & 0o7777;
    if meta.mtime() != STORE_MTIME.tv_sec
        || meta.mtime_nsec() != STORE_MTIME.tv_nsec
        || !(meta.is_dir() && mode == 0o555
            || meta.is_file() && matches!(mode, 0o444 | 0o555) && (shared || meta.nlink() == 1)
            || meta.is_symlink() && meta.nlink() == 1)
    {
        return Err(invalid("unexpected store object root"));
    }
    Ok(())
}

// Reproduce the canonical NAR stream for an existing object. A path, marker,
// or matching file size alone does not authenticate the cached contents.
// Files of a `shared` object, one recorded before a managed prefix linked
// it, may have extra links. Their contents are hashed all the same.
pub(super) fn encode(
    path: &Path,
    out: &mut impl Write,
    links: &Links,
    shared: bool,
) -> io::Result<()> {
    jdix_core::sealed::wait_until_sealed(path);
    string(out, MAGIC)?;
    let mut remaining = MAX_NODES - 1;
    encode_node(path, out, 0, &mut remaining, links, shared)
}

fn encode_node(
    path: &Path,
    out: &mut impl Write,
    depth: usize,
    remaining: &mut usize,
    links: &Links,
    shared: bool,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("stored tree exceeds depth limit"));
    }
    let meta = path.symlink_metadata()?;
    check_owner(path, &meta)?;
    if meta.mtime() != STORE_MTIME.tv_sec || meta.mtime_nsec() != STORE_MTIME.tv_nsec {
        return Err(invalid("noncanonical store modification time"));
    }
    let mode = meta.mode() & 0o7777;
    string(out, b"(")?;
    string(out, b"type")?;
    if meta.is_dir() && mode == 0o555 {
        string(out, b"directory")?;
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            *remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| invalid("too many entries"))?;
            names.push(entry?.file_name());
        }
        names.sort_unstable();
        for name in names {
            string(out, b"entry")?;
            string(out, b"(")?;
            string(out, b"name")?;
            string(out, name.as_bytes())?;
            string(out, b"node")?;
            encode_node(&path.join(name), out, depth + 1, remaining, links, shared)?;
            string(out, b")")?;
        }
    } else if meta.is_file() && matches!(mode, 0o444 | 0o555) && (shared || meta.nlink() == 1) {
        string(out, b"regular")?;
        if mode == 0o555 {
            string(out, b"executable")?;
            string(out, b"")?;
        }
        string(out, b"contents")?;
        out.write_all(&meta.len().to_le_bytes())?;
        super::copy_buffered(File::open(path)?, &mut *out)?;
        out.write_all(padding(meta.len()))?;
    } else if meta.is_symlink() {
        let target = links.upstream(&fs::read_link(path)?, depth)?;
        string(out, b"symlink")?;
        string(out, b"target")?;
        string(out, target.as_os_str().as_bytes())?;
    } else {
        return Err(invalid(
            "unexpected store node type, link count or permissions",
        ));
    }
    string(out, b")")
}
