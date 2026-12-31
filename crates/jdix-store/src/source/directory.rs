use super::tarball::{Capped, Spooled};
use super::{LargeSource, MAX_PATH, MAX_PATH_BYTES, PinnedArchive, Spool, invalid};
use crate::nar::{MAGIC, MAX_DEPTH, MAX_NODES, MAX_SOURCE_NODES, padding, write_string};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, readlinkat, statat};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
// How much of a file to read at once. The larger buffer only pays off for large files.
const COPY: usize = 8 << 10;
const COPY_LARGE: usize = 64 << 10;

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
    capture_source(root, include, empty_dirs, Vec::new())
}

/// The SHA-256 SRI of the archive that [nar_from_directory] returns for all of `root`,
/// without keeping the archive.
pub fn directory_nar_hash(root: &Path) -> io::Result<String> {
    let hash = capture_source(root, |_| true, &BTreeSet::new(), Hashing(Sha256::new()))?;
    Ok(super::sri(&hash.0.finalize().into()))
}

struct Hashing(Sha256);

impl Write for Hashing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PinnedArchive {
    /// Capture the same selection as [nar_from_directory_with_empty_dirs]. The hash
    /// describes the captured bytes and is not an external trust pin.
    ///
    /// An archive of more than 8 MiB goes to a temporary file in `spool` and is never in
    /// memory as a whole. It is read from there on demand, and each block is checked, so
    /// later changes in `root` have no effect. The archive stays in memory if the file
    /// cannot be made or written, for example because the disk is full, or if this process
    /// may not write a file of [LargeSource::MAX_NAR] bytes. [Self::kept_in_memory] then
    /// says why.
    pub fn capture(
        root: &Path,
        include: impl FnMut(&Path) -> bool,
        empty_dirs: &BTreeSet<PathBuf>,
        spool: Option<&Spool>,
    ) -> io::Result<Self> {
        let out = match spool {
            Some(spool) if spool.would_change(root) => Spooled::stay(format!(
                "making {} would change the source",
                spool.dir().display()
            )),
            spool => Spooled::new(spool),
        };
        capture_source(root, include, empty_dirs, out)?.archive()
    }
}

// Capture a source, as opposed to the output of a build.
fn capture_source<W: Write>(
    root: &Path,
    include: impl FnMut(&Path) -> bool,
    empty_dirs: &BTreeSet<PathBuf>,
    out: W,
) -> io::Result<W> {
    capture(
        root,
        include,
        empty_dirs,
        (super::large::MAX_LINK_BYTES, MAX_SOURCE_NODES),
        out,
    )
}

fn capture<W: Write>(
    root: &Path,
    mut include: impl FnMut(&Path) -> bool,
    empty_dirs: &BTreeSet<PathBuf>,
    (link_bytes, max_nodes): (usize, usize),
    out: W,
) -> io::Result<W> {
    let mut dir = File::from(open(root, READ | OFlags::DIRECTORY, Mode::empty())?);
    let mut snapshot = Snapshot::new(empty_dirs, link_bytes, max_nodes, out)?;
    snapshot.directory(&mut dir, Path::new(""), 0, &mut include)?;
    Ok(snapshot.out.inner)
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
            (LargeSource::MAX_NAR, MAX_NODES),
            Vec::new(),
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
    let mut snapshot = Snapshot::new(&empty, 0, MAX_NODES, Vec::new())?;
    snapshot.regular(file)?;
    Ok(snapshot.out.inner)
}

impl<'a, W: Write> Snapshot<'a, W> {
    fn new(
        empty_dirs: &'a BTreeSet<PathBuf>,
        link_bytes: usize,
        max_nodes: usize,
        out: W,
    ) -> io::Result<Self> {
        let mut snapshot = Self {
            empty_dirs,
            out: Capped {
                inner: out,
                left: LargeSource::MAX_NAR,
            },
            buf: Vec::new(),
            entries: max_nodes - 1,
            paths: MAX_PATH_BYTES,
            link_bytes,
        };
        write_string(&mut snapshot.out, MAGIC)?;
        Ok(snapshot)
    }
}

struct Snapshot<'a, W> {
    empty_dirs: &'a BTreeSet<PathBuf>,
    out: Capped<W>,
    // For the contents of files, on their way to `out`.
    buf: Vec<u8>,
    entries: usize,
    paths: usize,
    link_bytes: usize,
}

impl<W: Write> Snapshot<'_, W> {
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
        if len > self.out.left as u64 {
            return Err(invalid("source NAR exceeds size limit"));
        }
        self.tokens(&[b"(", b"type", b"regular"])?;
        if meta.permissions().mode() & 0o100 != 0 {
            self.tokens(&[b"executable", b""])?;
        }
        write_string(&mut self.out, b"contents")?;
        self.out.write_all(&len.to_le_bytes())?;
        let size = match len > COPY_LARGE as u64 {
            true => COPY_LARGE,
            false => COPY,
        };
        if self.buf.len() < size {
            self.buf.resize(size, 0);
        }
        let mut file = file.take(len + 1);
        let mut copied = 0;
        loop {
            match file.read(&mut self.buf) {
                Ok(0) => break,
                Ok(read) => {
                    self.out.write_all(&self.buf[..read])?;
                    copied += read as u64;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        if copied != len {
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
        let dir = crate::temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        symlink("one", root.join("a")).unwrap();
        symlink("two", root.join("sub/b")).unwrap();
        let all = |limit| {
            let limits = (limit, MAX_NODES);
            capture(root, |_| true, &BTreeSet::new(), limits, Vec::new())
        };
        assert!(all(6).is_ok());
        assert!(all(5).unwrap_err().to_string().contains("link targets"));
        assert!(
            capture(
                root,
                |path| path != Path::new("a"),
                &BTreeSet::new(),
                (3, MAX_NODES),
                Vec::new(),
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
        let dir = crate::temp::tempdir().unwrap();
        let deepest = crate::dirs::nest(dir.path(), 60);
        std::fs::write(deepest.join("bottom"), "found").unwrap();
        let nar = nar_from_directory(dir.path(), |_| true).unwrap();
        assert!(nar.windows(6).any(|w| w == b"bottom"));
    }

    // More than stays in memory, with every kind of entry.
    fn large_tree() -> crate::temp::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/empty")).unwrap();
        std::fs::create_dir(root.join("module")).unwrap();
        std::fs::write(root.join("module/file"), "left out").unwrap();
        std::fs::write(root.join("ignored"), "left out").unwrap();
        for i in 0..40u8 {
            std::fs::write(root.join(format!("a/{i}")), vec![i; 300_001]).unwrap();
        }
        let run = root.join("run");
        std::fs::write(&run, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("a/7", root.join("link")).unwrap();
        dir
    }

    #[test]
    fn a_large_source_is_the_same_in_a_file_and_in_memory() {
        let tree = large_tree();
        let root = tree.path();
        let include = |path: &Path| path != Path::new("ignored");
        let gitlinks = BTreeSet::from([PathBuf::from("module")]);
        let nar = nar_from_directory_with_empty_dirs(root, include, &gitlinks).unwrap();
        let hash = crate::source::nar_hash(&nar);
        let dir = crate::temp::tempdir().unwrap();
        let (spool, missing) = (Spool::new(dir.path()), Spool::new(dir.path().join("no")));
        // Without the directory, as before there was a file at all.
        for (spool, resident) in [(None, true), (Some(&missing), true), (Some(&spool), false)] {
            let archive = PinnedArchive::capture(root, include, &gitlinks, spool).unwrap();
            assert_eq!(archive.is_resident(), resident);
            assert_eq!(archive.nar_hash(), hash);
            assert!(*archive.nar().unwrap() == nar);
        }
        // Nobody else can find the file.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let archive = PinnedArchive::capture(root, include, &gitlinks, Some(&spool)).unwrap();
        std::fs::write(root.join("a/7"), "changed later").unwrap();
        let source = archive.index().unwrap();
        assert_eq!(source.file("link").unwrap(), [7; 300_001]);
        assert_eq!(source.read_dir("module").unwrap().count(), 0);
        assert!(source.file("ignored").is_err());
    }

    #[test]
    fn a_large_source_is_never_in_memory_as_a_whole() {
        let tree = large_tree();
        let dir = crate::temp::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let captured = capture_source(
            tree.path(),
            |_| true,
            &BTreeSet::new(),
            Spooled::new(Some(&spool)),
        )
        .unwrap();
        assert!(
            captured.held() <= (8 << 20) + COPY_LARGE,
            "{}",
            captured.held()
        );
        let archive = captured.archive().unwrap();
        assert!(archive.nar_size() > 11 << 20);
        assert_eq!(directory_nar_hash(tree.path()).unwrap(), archive.nar_hash());
    }

    // Going over the limit would kill the process.
    #[test]
    fn a_large_source_stays_in_memory_under_a_limit_for_files() {
        if !crate::dirs::with_limit(rustix::process::Resource::Fsize, 1 << 20) {
            return;
        }
        let tree = large_tree();
        let dir = crate::temp::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let none = BTreeSet::new();
        let archive = PinnedArchive::capture(tree.path(), |_| true, &none, Some(&spool)).unwrap();
        assert!(archive.is_resident());
        let reason = archive.kept_in_memory().unwrap();
        assert!(reason.contains("1048576 bytes"), "{reason}");
    }

    #[test]
    fn a_directory_for_files_is_made_only_if_one_is_needed() {
        let tree = large_tree();
        let root = tree.path();
        let none = BTreeSet::new();
        let tmp = crate::temp::tempdir().unwrap();
        let dir = tmp.path().join("cache/inputs");
        let spool = Spool::made_on_use(&dir);
        let small = |path: &Path| path == Path::new("run");
        let archive = PinnedArchive::capture(root, small, &none, Some(&spool)).unwrap();
        assert!(archive.is_resident() && archive.kept_in_memory().is_none());
        assert!(!tmp.path().join("cache").exists());
        let archive = PinnedArchive::capture(root, |_| true, &none, Some(&spool)).unwrap();
        assert!(!archive.is_resident() && archive.kept_in_memory().is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // Not in the source itself, and not if others could change it.
        let hash = archive.nar_hash();
        let inside = Spool::made_on_use(root.join("run.cache/inputs"));
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o777);
        std::fs::set_permissions(&shared, mode).unwrap();
        for spool in [inside, Spool::made_on_use(shared)] {
            let archive = PinnedArchive::capture(root, |_| true, &none, Some(&spool)).unwrap();
            assert!(archive.is_resident() && archive.kept_in_memory().is_some());
            assert_eq!(archive.nar_hash(), hash);
        }
        assert!(!root.join("run.cache").exists());
    }

    #[test]
    fn a_file_in_a_source_has_to_stay_a_regular_file_of_its_size() {
        // The size of these is 0 until they are read.
        #[cfg(target_os = "linux")]
        {
            let err = PinnedArchive::capture(
                Path::new("/proc/sys/kernel"),
                |path| path == Path::new("ostype"),
                &BTreeSet::new(),
                None,
            );
            let err = err.unwrap_err().to_string();
            assert_eq!(err, "source file changed size");
        }
        let dir = crate::temp::tempdir().unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("s")).unwrap();
        let err = PinnedArchive::capture(dir.path(), |_| true, &BTreeSet::new(), None);
        let err = err.unwrap_err().to_string();
        assert_eq!(err, "unsupported local source file type");
    }
}
