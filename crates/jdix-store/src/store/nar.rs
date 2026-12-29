//! [Nix Archive format](https://nix.dev/manual/nix/latest/protocols/nix-archive)
use super::syncs::Syncs;
use super::{HashSet, PREFIX, Stage, invalid};
use crate::nar::{self, MAGIC, MAX_DEPTH, MAX_SOURCE_NODES, Sink, padding, write_string as string};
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
/// one of the few NixOS and nixpkgs make to a path of the system, which is kept as signed
/// and never followed. From a private store, the relative one that systemd has
/// leads to some other file until relocation writes the absolute target.
///
/// `path` is the link's own, and its last `depth` names are its place in the object.
fn check_link(path: &Path, target: &[u8], depth: usize) -> io::Result<()> {
    if is_kept(path, target, depth) {
        return Ok(());
    }
    nar::check_link(target, depth)
}

/// Whether the link is one out of the store that any object may have.
fn is_kept(path: &Path, target: &[u8], depth: usize) -> bool {
    jdix_core::is_system_link_at(target, depth)
        || jdix_core::is_fhs_link_at(path, depth, Path::new(OsStr::from_bytes(target)))
}

/// The components of a checked path in an object.
fn parts(path: &str) -> Vec<String> {
    let parts = path.split('/').filter(|part| *part != ".");
    parts.map(str::to_owned).collect()
}

fn at_fault(reason: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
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

/// Most links that lead from one in an object to a file in a dependency. Links
/// that are a whole object were always followed 16 times, and then one more to
/// a file beside it.
const MAX_HOPS: usize = 17;

/// Whether the signed references of an object, given by name, have a whole
/// store path. An error if they aren't known.
pub(super) type References<'a> = dyn Fn(&str, &str) -> io::Result<bool> + Sync + 'a;

/// For links that are kept as signed, or that may not leave their object.
pub(super) fn no_references(name: &str, _: &str) -> io::Result<bool> {
    Err(super::unrecorded(name))
}

#[derive(Clone)]
pub(super) struct Links<'a> {
    pub store: &'a Path,
    /// The objects that the signed references allow links into, by name.
    pub dependencies: HashSet<&'a str>,
    /// The name of the object itself, whose links into itself by that name lead
    /// to the staged tree until it is published. Not for a verbatim object.
    pub own: Option<&'a str>,
    /// Those of a dependency, whose own links may lead into them.
    pub references: &'a References<'a>,
    /// Most entries that an object to extract may have.
    pub max_nodes: usize,
    /// Keep every target exactly as signed, without checking or following it.
    pub verbatim: bool,
    /// Require a root symlink's `/nix/store/<dep>` target to be in `dependencies`.
    pub check_root_reference: bool,
    /// The object's fingerprint already matched ([super::fingerprint::matched]).
    pub fingerprinted: bool,
    /// Collect each path linked inside a dependency or the object itself,
    /// relative to the store, instead of looking at it. A staged object may
    /// not be complete, nor its dependencies published:
    /// [Links::check_deferred] must pass once they are and before the object
    /// is.
    pub deferred: Option<&'a Mutex<BTreeSet<String>>>,
    /// See [crate::Client::with_tree_check].
    pub tree_check: Option<&'a crate::TreeCheck>,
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

    /// Check the links an object collected in [Links::deferred], which is still
    /// staged at `tree`.
    pub(super) fn check_deferred(&self, paths: &BTreeSet<String>, tree: &Path) -> io::Result<()> {
        // Whether each link may name a whole dependency was settled when it
        // was collected.
        paths
            .iter()
            .try_for_each(|path| self.check_target(path, true, Some(tree)))
    }

    fn check_dependency(&self, path: &str, allow_whole: bool) -> io::Result<()> {
        self.check_target(path, allow_whole, None)
    }

    fn check_target(&self, path: &str, allow_whole: bool, staged: Option<&Path>) -> io::Result<()> {
        let (name, suffix) = check_dependency_syntax(path, allow_whole)?;
        if !self.dependencies.contains(name) {
            return Err(invalid("unverified symlink dependency"));
        }
        if let (Some(deferred), None) = (self.deferred, staged) {
            let mut deferred = deferred.lock().unwrap_or_else(|e| e.into_inner());
            if !deferred.contains(path) {
                deferred.insert(path.to_owned());
            }
            return Ok(());
        }
        let mut name = name.to_owned();
        let mut tail = suffix.map(parts).unwrap_or_default();
        let mut passed = BTreeSet::new();
        loop {
            let root = match staged {
                Some(tree) if self.own == Some(&*name) => tree.to_owned(),
                _ => self.store.join(&name),
            };
            let mut local = root.clone();
            // What comes after a folder on the way that is a link itself.
            let mut rest = Vec::new();
            if !root.symlink_metadata()?.is_symlink() {
                let mut linked = None;
                for (passed, component) in tail.iter().enumerate() {
                    let meta = local.symlink_metadata()?;
                    if meta.is_symlink() {
                        linked = Some(passed);
                        break;
                    }
                    if !meta.is_dir() {
                        return Err(invalid("invalid dependency directory"));
                    }
                    local.push(component);
                }
                if let Some(passed) = linked {
                    rest = tail.split_off(passed);
                } else {
                    let meta = local.symlink_metadata()?;
                    if meta.is_file() || meta.is_dir() {
                        return Ok(());
                    }
                    if !meta.is_symlink() {
                        return Err(invalid("unsupported dependency symlink target"));
                    }
                }
            }
            let at = std::iter::once(name.as_str())
                .chain(tail.iter().chain(&rest).map(String::as_str))
                .collect::<Vec<_>>()
                .join("/");
            if passed.contains(&at) {
                return Err(at_fault(format!("symlinks go in a circle at {PREFIX}{at}")));
            }
            if passed.len() == MAX_HOPS {
                return Err(at_fault(format!(
                    "more than {MAX_HOPS} symlinks in a row, the next at {PREFIX}{at}"
                )));
            }
            passed.insert(at);
            let target = fs::read_link(&local)?;
            let Some(raw) = target.to_str() else {
                // A name in any bytes was always accepted for a file beside it.
                let beside = target.file_name() == Some(target.as_os_str());
                if local != root
                    && rest.is_empty()
                    && beside
                    && local.with_file_name(&target).symlink_metadata()?.is_file()
                {
                    return Ok(());
                }
                return Err(invalid("unsupported dependency symlink target"));
            };
            // A dependency's own root may be a verified store symlink (`<dep>`
            // or `<dep>/<suffix>`), which names the rest of the path in there.
            // It was compared with the references when that was published. Not
            // here, as a store without records accepted such links before.
            if local == root {
                let (next, suffix) = check_dependency_syntax(raw, true)?;
                if crate::metadata::path_hash(&format!("{PREFIX}{next}")).is_none() {
                    return Err(invalid("unsupported dependency symlink target"));
                }
                tail.splice(0..0, suffix.map(parts).unwrap_or_default());
                name = next.to_owned();
            } else {
                (name, tail) = self.follow(&name, &tail, raw)?;
                tail.append(&mut rest);
            }
        }
    }

    /// Where a link of the dependency `name`, at `tail` in it, leads: to
    /// another place in it, or into one that its own references name. The
    /// dependency was checked the same way when it was published, so nothing
    /// outside the verified closure is reached. Each folder on the way there
    /// is still to be checked.
    fn follow(&self, name: &str, tail: &[String], raw: &str) -> io::Result<(String, Vec<String>)> {
        let depth = tail.len();
        let unsupported = || invalid("unsupported dependency symlink target");
        // The two forms that [Links::local] writes for another object. Only
        // the first can name all of it.
        let other = match raw.strip_prefix(&"../".repeat(depth)) {
            Some(path) => Some((path, true)),
            None => raw.strip_prefix(SIBLING).and_then(|signed| {
                let offset = nar::sibling(signed.as_bytes(), depth)?;
                Some((&signed[offset..], false))
            }),
        };
        if let Some((path, allow_whole)) = other {
            let (next, suffix) = check_dependency_syntax(path, allow_whole)?;
            let referenced = || match self.own == Some(name) {
                // Its record can be missing, but its references are known here.
                true => Ok(self.dependencies.contains(next)),
                false => (self.references)(name, &format!("{PREFIX}{next}")),
            };
            if next != name && !referenced()? {
                return Err(invalid("symlink of a dependency to an unverified object"));
            }
            return Ok((next.to_owned(), suffix.map(parts).unwrap_or_default()));
        }
        nar::check_link(raw.as_bytes(), depth).map_err(|_| unsupported())?;
        // Only `.` alone, the folder of the link, which is a real one that was
        // passed on the way. After a name, it would need that to be a folder.
        if raw != "." && matches!(raw.rsplit('/').next(), Some("." | "..")) {
            return Err(unsupported());
        }
        // Every `..` comes before the first name, and the folders that it
        // leaves are real ones.
        let mut path = tail[..depth - 1].to_vec();
        for part in raw.split('/') {
            match part {
                "" => return Err(unsupported()),
                "." => {}
                ".." => {
                    path.pop();
                }
                name => path.push(name.to_owned()),
            }
        }
        Ok((name.to_owned(), path))
    }

    fn local(&self, link: &Path, target: &Path, depth: usize) -> io::Result<PathBuf> {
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
            self.check_dependency(path, true)?;
            return Ok(format!("{}{path}", "../".repeat(depth)).into());
        }
        let raw = target.as_os_str().as_bytes();
        if let Some(offset) = nar::sibling(raw, depth) {
            self.check_sibling(&raw[offset..])?;
            let mut local = std::ffi::OsString::from(SIBLING);
            local.push(target);
            return Ok(local.into());
        }
        check_link(link, raw, depth)?;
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
    fn upstream(&self, link: &Path, target: &Path, depth: usize) -> io::Result<PathBuf> {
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
        if is_kept(link, raw, depth) {
            return Ok(target.to_owned());
        }
        if let Some(path) = target
            .to_str()
            .and_then(|s| s.strip_prefix(&"../".repeat(depth)))
        {
            self.check_dependency(path, true)?;
            return Ok(format!("{PREFIX}{path}").into());
        }
        if let Some(signed) = raw.strip_prefix(SIBLING.as_bytes())
            && let Some(offset) = nar::sibling(signed, depth)
        {
            self.check_sibling(&signed[offset..])?;
            return Ok(Path::new(OsStr::from_bytes(signed)).to_owned());
        }
        check_link(link, raw, depth)?;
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
    syncs: &mut Syncs,
) -> io::Result<(Stage, PathBuf)> {
    let extracted = nar::decode(input, links.max_nodes, |root| {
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
            syncs,
        })
    })?;
    Ok((extracted.stage, extracted.tree))
}

struct Extraction<'a> {
    links: &'a Links<'a>,
    stage: Stage,
    tree: PathBuf,
    directories: &'a mut Vec<PathBuf>,
    syncs: &'a mut Syncs,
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
        self.syncs.file(file)
    }

    fn symlink(&mut self, path: &[u8], target: Vec<u8>, depth: usize, _: &R) -> io::Result<()> {
        let target = Path::new(OsStr::from_bytes(&target));
        let path = self.path(path);
        symlink(self.links.local(&path, target, depth)?, &path)?;
        normalize_mtime(&path)?;
        self.syncs.link();
        Ok(())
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
// it, may have extra links. Their contents are hashed all the same. With
// `stale`, symbolic links with another time are added to it, not refused.
pub(super) fn encode(
    path: &Path,
    out: &mut impl Write,
    links: &Links,
    shared: bool,
    stale: Option<&mut Vec<PathBuf>>,
) -> io::Result<()> {
    jdix_core::sealed::wait_until_sealed(path);
    string(out, MAGIC)?;
    let mut tree = Encoding {
        remaining: MAX_SOURCE_NODES - 1,
        links,
        shared,
        stale,
    };
    encode_node(path, out, 0, &mut tree)
}

struct Encoding<'a> {
    /// How many more entries it may have.
    remaining: usize,
    links: &'a Links<'a>,
    shared: bool,
    stale: Option<&'a mut Vec<PathBuf>>,
}

fn encode_node(
    path: &Path,
    out: &mut impl Write,
    depth: usize,
    tree: &mut Encoding,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("stored tree exceeds depth limit"));
    }
    let meta = path.symlink_metadata()?;
    check_owner(path, &meta)?;
    if meta.mtime() != STORE_MTIME.tv_sec || meta.mtime_nsec() != STORE_MTIME.tv_nsec {
        match &mut tree.stale {
            Some(stale) if meta.is_symlink() => stale.push(path.to_owned()),
            _ => return Err(invalid("noncanonical store modification time")),
        }
    }
    let mode = meta.mode() & 0o7777;
    string(out, b"(")?;
    string(out, b"type")?;
    if meta.is_dir() && mode == 0o555 {
        string(out, b"directory")?;
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            tree.remaining = tree
                .remaining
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
            encode_node(&path.join(name), out, depth + 1, tree)?;
            string(out, b")")?;
        }
    } else if meta.is_file() && matches!(mode, 0o444 | 0o555) && (tree.shared || meta.nlink() == 1)
    {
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
        let target = tree.links.upstream(path, &fs::read_link(path)?, depth)?;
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
