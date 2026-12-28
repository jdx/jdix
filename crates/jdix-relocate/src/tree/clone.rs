//! Clone each directory of a sealed store object that relocation leaves
//! unchanged with one `fclonefileat`, instead of creating, cloning and
//! sealing every entry below it. An unchanged file in a directory that
//! relocation changes is cloned the same way, without reading, rewriting
//! and hashing it a second time.
//!
//! Only our own sealed store objects qualify. Every node in such a
//! directory is owned by this user, carries no file flags and no extended
//! attributes, and has its sealed mode. Directories and files also have the
//! store's normalized modification time. A clone keeps those modes, so the
//! tree is already in the state [super::seal] leaves a written copy in, and
//! [super::seal] still clears any ACL. Files keep the input's modification
//! time, where a written copy gets the current time or, for a script with
//! renamed words, [crate::binary::RENAMED_MTIME]: the store's time keeps CPython's
//! timestamp caches consistent with their sources. Its digest is the one the per-file copy computes, from the same bytes.
//!
//! As for directories and links the per-file copy creates, the device
//! cache flush in [super::CopyState::finish] makes a clone durable. Its
//! blocks are the input's, which the store already synced.
//!
//! Deciding "unchanged" runs the same rewrite the per-file copy runs, on
//! a copy of each file's bytes. Anything else, such as a terminfo record, a
//! file over the clone scan limit or a rewrite error, counts as changed and
//! goes through the per-file copy, which reports any error itself.

use super::{
    DirectoryDigest, Object, Paths, check_linked_package, check_linked_python_cache,
    directory_names, file_digest, input_limit, link_digest, read_file, rewrite_whole, sealed_mode,
};
use crate::Report;
use jdix_core::tree::Identity;
use sha2::Digest as _;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The store's modification time for every entry, in seconds.
const STORE_MTIME: i64 = 1;

/// Pre-scanning holds both the original bytes and a rewrite copy in memory,
/// so cap it at 256 MiB and let larger files fall back to the per-file copy.
const CLONE_SCAN_LIMIT: u64 = 256 << 20;

/// The outermost unchanged directories of one object, and the unchanged
/// files in its other directories, by input path, with the digest the
/// per-file copy would compute and the scanned identity.
pub(super) type Unchanged = HashMap<PathBuf, ([u8; 32], Identity)>;

/// Find the entries of the object at `root` that can be cloned whole.
pub(super) fn scan(
    root: &Path,
    paths: &Paths,
    source: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> Unchanged {
    let mut found = Unchanged::new();
    let uid = rustix::process::geteuid().as_raw();
    let ctx = ScanContext {
        paths,
        source,
        roots,
        uid,
    };
    if let Some(Node {
        digest,
        clone: Some(identity),
    }) = node(root, 0, &ctx, &mut found)
    {
        found.insert(root.to_owned(), (digest, identity));
    }
    found
}

struct ScanContext<'a> {
    paths: &'a Paths,
    source: &'a str,
    roots: &'a BTreeMap<String, PathBuf>,
    uid: u32,
}

struct Node {
    digest: [u8; 32],
    /// Set for a directory or a regular file, not a link.
    clone: Option<Identity>,
}

/// A node that relocation leaves unchanged and that qualifies for cloning,
/// with its digest. A directory that does not qualify still records its
/// children that do.
fn node(input: &Path, depth: usize, ctx: &ScanContext<'_>, found: &mut Unchanged) -> Option<Node> {
    if depth > 256 {
        return None;
    }
    let meta = input.symlink_metadata().ok()?;
    let plain = meta.uid() == ctx.uid && meta.st_flags() == 0 && no_attributes(input);
    let stored = meta.mtime() == STORE_MTIME && meta.mtime_nsec() == 0;
    if meta.is_dir() {
        let names = directory_names(input).ok()?;
        let mut digest = DirectoryDigest::new();
        let mut children = Vec::with_capacity(names.len());
        // A copy that gets another entry is no clone.
        let added = super::racket::link(input, depth, ctx.paths, ctx.source).is_some();
        let mut whole = plain && stored && !added && meta.mode() & 0o7777 == 0o555;
        for name in &names {
            let path = input.join(name);
            let child = node(&path, depth + 1, ctx, found);
            match &child {
                Some(child) => digest.add(name, child.digest),
                None => whole = false,
            }
            children.push((path, child));
        }
        if whole {
            return Some(Node {
                digest: digest.finish(),
                clone: Some((meta.dev() as _, meta.ino())),
            });
        }
        for (path, child) in children {
            if let Some(Node {
                digest,
                clone: Some(identity),
            }) = child
            {
                found.insert(path, (digest, identity));
            }
        }
        return None;
    }
    if !plain {
        return None;
    }
    if meta.is_symlink() {
        check_linked_python_cache(input, depth, ctx.paths, ctx.source, ctx.roots).ok()?;
        check_linked_package(input, depth, ctx.paths, ctx.source, ctx.roots).ok()?;
        let target = fs::read_link(input).ok()?;
        super::context::check_link(&target, ctx.paths, ctx.roots).ok()?;
        // The copy decides about it once it knows every cache.
        if super::fontconfig::cache_name(&target).is_some() {
            return None;
        }
        if ctx.paths.link_at(input, &target, depth).ok()? != target {
            return None;
        }
        return Some(Node {
            digest: link_digest(&target),
            clone: None,
        });
    }
    let executable = meta.mode() & 0o111 != 0;
    let limit = input_limit().min(CLONE_SCAN_LIMIT);
    if !meta.is_file()
        || !stored
        || meta.mode() & 0o7777 != sealed_mode(executable)
        || meta.len() > limit
    {
        return None;
    }
    let data = read_file(input, limit).ok()?;
    if !executable && depth == 4 && crate::terminfo::candidate(input, &data) {
        return None;
    }
    let mut rewritten = data.clone();
    let mut report = Report::default();
    let rewritten_as = rewrite_whole(
        input,
        &mut rewritten,
        depth,
        ctx.paths,
        ctx.source,
        &mut report,
        // Slow work only for the copy itself.
        (None, None),
    )
    .ok()?;
    let object = Object::new(input, depth, ctx.paths, ctx.source, ctx.roots).ok()?;
    object.check_cache(&rewritten).ok()?;
    if rewritten_as.sign || rewritten != data || report != Report::default() {
        return None;
    }
    Some(Node {
        digest: file_digest(executable)
            .chain_update(&data)
            .finalize()
            .into(),
        clone: Some((meta.dev() as _, meta.ino())),
    })
}

// Neither listed attributes nor the ACL, which listxattr hides. An ACL is
// cleared on the clone by sealing, but none is expected in the store.
fn no_attributes(path: &Path) -> bool {
    matches!(rustix::fs::llistxattr(path, &mut [0u8; 0][..]), Ok(0))
}

/// Clone the input directory or file `input`, still the scanned
/// `identity`, to `output`. Returns false, leaving `output` absent, where
/// the filesystem cannot clone it, such as across volumes.
pub(super) fn entry(input: &Path, output: &Path, identity: Identity) -> io::Result<bool> {
    use rustix::fs::{CloneFlags, Mode, OFlags, fclonefileat, fstat, open};
    use rustix::io::Errno;
    // Non-blocking, so that a FIFO swapped in cannot stall the open.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let source = open(input, flags, Mode::empty())?;
    if jdix_core::tree::identity(&fstat(&source)?) != identity {
        return Err(crate::invalid(format!(
            "{} changed during relocation",
            input.display()
        )));
    }
    let (Some(parent), Some(name)) = (output.parent(), output.file_name()) else {
        return Err(crate::invalid("expected a named output"));
    };
    let parent = open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    match fclonefileat(
        &source,
        &parent,
        name,
        CloneFlags::NOFOLLOW | CloneFlags::NOOWNERCOPY,
    ) {
        Ok(()) => {
            #[cfg(test)]
            super::TREE_CLONES.with(|n| n.set(n.get() + 1));
            Ok(true)
        }
        // Another volume or a filesystem without clones.
        Err(Errno::XDEV | Errno::NOTSUP | Errno::OPNOTSUPP | Errno::NOSYS) => {
            match output.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                _ => Err(crate::invalid(format!(
                    "refused clone left {}",
                    output.display()
                ))),
            }
        }
        Err(e) => Err(e.into()),
    }
}
