use super::{LargeSource, Limited, MAX_PATH, MAX_PATH_BYTES, invalid};
use crate::nar::{MAGIC, MAX_DEPTH, MAX_NODES, MAX_SOURCE_NODES, padding, write_string};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, readlinkat, statat};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// Capture a local source directory as a canonical, uncompressed Nix archive.
///
/// The caller chooses a trusted root and selects relative paths to include.
/// Returning false for a directory excludes its whole subtree. Include all
/// paths for a Nix `path:` source, or select tracked paths and their parents
/// for a Git worktree. No ignore rules are applied implicitly. Symlinks are
/// copied as link text, never traversed. The archive, paths and link targets
/// must fit the same bounds as [LargeSource::verify]. Only the owner execute bit matters.
/// This is a bounded read, not an atomic filesystem snapshot. Use the
/// returned bytes for both hashing and evaluation, never reopen the inputs.
pub fn nar_from_directory(root: &Path, include: impl FnMut(&Path) -> bool) -> io::Result<Vec<u8>> {
    nar_from_directory_with_empty_dirs(root, include, &BTreeSet::new())
}

/// Like [nar_from_directory], but encode selected entries in `empty_dirs`
/// as empty directories regardless of their on-disk type. Paths are relative
/// to the root and only matched against entries encountered during traversal.
/// Missing or excluded paths add nothing. Matching entries are never opened,
/// followed, or descended into.
pub fn nar_from_directory_with_empty_dirs(
    root: &Path,
    include: impl FnMut(&Path) -> bool,
    empty_dirs: &BTreeSet<PathBuf>,
) -> io::Result<Vec<u8>> {
    capture(
        root,
        include,
        empty_dirs,
        super::large::MAX_LINK_BYTES,
        MAX_SOURCE_NODES,
    )
}

fn capture(
    root: &Path,
    mut include: impl FnMut(&Path) -> bool,
    empty_dirs: &BTreeSet<PathBuf>,
    link_bytes: usize,
    max_nodes: usize,
) -> io::Result<Vec<u8>> {
    let mut dir = File::from(open(root, READ | OFlags::DIRECTORY, Mode::empty())?);
    let mut snapshot = Snapshot::new(empty_dirs, link_bytes, max_nodes)?;
    snapshot.directory(&mut dir, Path::new(""), 0, &mut include)?;
    Ok(snapshot.out.bytes)
}

/// A derivation may write a single file directly to $out. Never resolve
/// the output through a symlink or wait for a writer on a pipe.
pub(super) fn output_nar(root: &Path) -> io::Result<Vec<u8>> {
    let kind = root.symlink_metadata()?.file_type();
    if kind.is_dir() {
        // The index of a captured output borrows its link targets from the
        // archive, so the archive's size limit bounds them too.
        return capture(
            root,
            |_| true,
            &BTreeSet::new(),
            LargeSource::MAX_NAR,
            MAX_NODES,
        );
    }
    if !kind.is_file() {
        return Err(invalid("expected a directory or regular output file"));
    }
    let file = File::from(open(
        root,
        READ | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )?);
    let empty = BTreeSet::new();
    let mut snapshot = Snapshot::new(&empty, 0, MAX_NODES)?;
    snapshot.regular(file)?;
    Ok(snapshot.out.bytes)
}

impl<'a> Snapshot<'a> {
    fn new(
        empty_dirs: &'a BTreeSet<PathBuf>,
        link_bytes: usize,
        max_nodes: usize,
    ) -> io::Result<Self> {
        let mut snapshot = Self {
            empty_dirs,
            out: Limited {
                bytes: Vec::new(),
                max: LargeSource::MAX_NAR,
            },
            entries: max_nodes - 1,
            paths: MAX_PATH_BYTES,
            link_bytes,
        };
        write_string(&mut snapshot.out, MAGIC)?;
        Ok(snapshot)
    }
}

struct Snapshot<'a> {
    empty_dirs: &'a BTreeSet<PathBuf>,
    out: Limited,
    entries: usize,
    paths: usize,
    link_bytes: usize,
}

impl Snapshot<'_> {
    fn directory(
        &mut self,
        dir: &mut File,
        path: &Path,
        depth: usize,
        include: &mut impl FnMut(&Path) -> bool,
    ) -> io::Result<()> {
        let mut names = Vec::new();
        for item in Dir::read_from(&*dir)? {
            let item = item?;
            let raw = item.file_name().to_bytes();
            if matches!(raw, b"." | b"..") {
                continue;
            }
            let child = path.join(OsStr::from_bytes(raw));
            if !include(&child) {
                continue;
            }
            if depth >= MAX_DEPTH || raw.len() > 255 || child.as_os_str().len() > MAX_PATH {
                return Err(invalid("source path exceeds NAR limits"));
            }
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or_else(|| invalid("too many source entries"))?;
            self.paths = self
                .paths
                .checked_sub(child.as_os_str().len())
                .ok_or_else(|| invalid("source paths exceed budget"))?;
            names.push(raw.to_vec());
        }
        names.sort_unstable();
        self.tokens(&[b"(", b"type", b"directory"])?;
        for raw in names {
            let name = OsStr::from_bytes(&raw);
            let child = path.join(name);
            self.tokens(&[b"entry", b"(", b"name", &raw, b"node"])?;
            let stat = statat(&*dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(stat.st_mode) {
                _ if self.empty_dirs.contains(&child) => {
                    self.tokens(&[b"(", b"type", b"directory", b")"])?;
                }
                FileType::Directory => {
                    let sub = File::from(openat(
                        &*dir,
                        name,
                        READ | OFlags::DIRECTORY,
                        Mode::empty(),
                    )?);
                    // Hold only the directory being captured, whatever
                    // the depth.
                    crate::dirs::within(dir, sub, |sub| {
                        self.directory(sub, &child, depth + 1, include)
                    })?;
                }
                FileType::RegularFile => {
                    // A concurrent swap to a FIFO must not block the caller.
                    let file = File::from(openat(
                        &*dir,
                        name,
                        READ | OFlags::NONBLOCK | OFlags::NOCTTY,
                        Mode::empty(),
                    )?);
                    self.regular(file)?;
                }
                FileType::Symlink => {
                    let target = readlinkat(&*dir, name, Vec::new())?;
                    let target = target.as_bytes();
                    if target.is_empty() || target.len() > MAX_PATH {
                        return Err(invalid("invalid symlink target"));
                    }
                    self.link_bytes = self
                        .link_bytes
                        .checked_sub(target.len())
                        .ok_or_else(|| invalid("source NAR link targets exceed limit"))?;
                    self.tokens(&[b"(", b"type", b"symlink", b"target", target, b")"])?;
                }
                _ => return Err(invalid("unsupported local source file type")),
            }
            write_string(&mut self.out, b")")?;
        }
        write_string(&mut self.out, b")")
    }

    fn regular(&mut self, file: File) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(invalid("source file changed type"));
        }
        let len = meta.len();
        if len > (self.out.max - self.out.bytes.len()) as u64 {
            return Err(invalid("source NAR exceeds size limit"));
        }
        self.tokens(&[b"(", b"type", b"regular"])?;
        if meta.permissions().mode() & 0o100 != 0 {
            self.tokens(&[b"executable", b""])?;
        }
        write_string(&mut self.out, b"contents")?;
        self.out.write_all(&len.to_le_bytes())?;
        if io::copy(&mut file.take(len + 1), &mut self.out)? != len {
            return Err(invalid("source file changed size"));
        }
        self.out.write_all(padding(len))?;
        write_string(&mut self.out, b")")
    }

    fn tokens(&mut self, tokens: &[&[u8]]) -> io::Result<()> {
        for token in tokens {
            write_string(&mut self.out, token)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn link_budget_counts_only_selected_targets_and_is_shared_across_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        symlink("one", root.join("a")).unwrap();
        symlink("two", root.join("sub/b")).unwrap();
        let all = |limit| capture(root, |_| true, &BTreeSet::new(), limit, MAX_NODES);
        assert!(all(6).is_ok());
        assert!(all(5).unwrap_err().to_string().contains("link targets"));
        assert!(
            capture(
                root,
                |path| path != Path::new("a"),
                &BTreeSet::new(),
                3,
                MAX_NODES
            )
            .is_ok()
        );
    }

    // A NAR allows 64 levels. Fewer descriptors than levels still suffice.
    #[test]
    fn captures_deep_trees_with_few_descriptors() {
        if !crate::dirs::with_descriptor_limit(32) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let deepest = crate::dirs::nest(dir.path(), 60);
        std::fs::write(deepest.join("bottom"), "found").unwrap();
        let nar = nar_from_directory(dir.path(), |_| true).unwrap();
        assert!(nar.windows(6).any(|w| w == b"bottom"));
    }
}
