//! [Nix Archive format](https://nix.dev/manual/nix/latest/protocols/nix-archive)
use super::{Stage, invalid};
use crate::nar::{self, MAGIC, MAX_DEPTH, MAX_NODES, Sink, padding};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

fn check_link(target: &Path, depth: usize) -> io::Result<()> {
    // Permit leading .. within this object. After a named component, .. is
    // unsafe because that component may itself be a link to another directory.
    if target.as_os_str().is_empty() || depth == 0 {
        return Err(invalid("invalid symlink"));
    }
    let mut parents = depth - 1;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => parents = 0,
            Component::ParentDir if parents > 0 => parents -= 1,
            _ => return Err(invalid("symlink may escape store object")),
        }
    }
    Ok(())
}

const FILE_ROOT: &str = "file";
pub(super) const FILE_SUFFIX_LEN: usize = 1 + FILE_ROOT.len();

pub(super) fn extract(
    input: impl Read,
    store: &Path,
    basename_len: usize,
    directories: &mut Vec<PathBuf>,
) -> io::Result<(Stage, PathBuf)> {
    let extracted = nar::decode(input, |root| {
        // Match final path lengths even while staging. Directory roots fill
        // the stage itself. File roots require one extra path component.
        let suffix = match root {
            nar::Root::File => FILE_SUFFIX_LEN,
            nar::Root::Directory => 0,
        };
        let stage = Stage::new(store, basename_len - suffix)?;
        let tree = match root {
            nar::Root::File => stage.dir.path().join(FILE_ROOT),
            nar::Root::Directory => stage.dir.path().to_owned(),
        };
        Ok(Extraction {
            stage,
            tree,
            directories,
        })
    })?;
    Ok((extracted.stage, extracted.tree))
}

struct Extraction<'a> {
    stage: Stage,
    tree: PathBuf,
    directories: &'a mut Vec<PathBuf>,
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
        let mut file = File::create_new(self.path(path))?;
        if io::copy(&mut input.take(len), &mut file)? != len {
            return Err(invalid("truncated NAR file"));
        }
        let mode = if executable { 0o555 } else { 0o444 };
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()
    }

    fn symlink(&mut self, path: &[u8], target: Vec<u8>, depth: usize) -> io::Result<()> {
        let target = Path::new(OsStr::from_bytes(&target));
        check_link(target, depth)?;
        symlink(target, self.path(path))
    }
}

// Reproduce the canonical NAR stream for an existing object. A path, marker,
// or matching file size alone does not authenticate the cached contents.
pub(super) fn encode(path: &Path, out: &mut impl Write) -> io::Result<()> {
    string(out, MAGIC)?;
    let mut remaining = MAX_NODES - 1;
    encode_node(path, out, 0, &mut remaining)
}

fn string(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len() as u64;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(bytes)?;
    out.write_all(padding(len))
}

fn encode_node(
    path: &Path,
    out: &mut impl Write,
    depth: usize,
    remaining: &mut usize,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("stored tree exceeds depth limit"));
    }
    let meta = path.symlink_metadata()?;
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
            encode_node(&path.join(name), out, depth + 1, remaining)?;
            string(out, b")")?;
        }
    } else if meta.is_file() && matches!(mode, 0o444 | 0o555) && meta.nlink() == 1 {
        string(out, b"regular")?;
        if mode == 0o555 {
            string(out, b"executable")?;
            string(out, b"")?;
        }
        string(out, b"contents")?;
        out.write_all(&meta.len().to_le_bytes())?;
        io::copy(&mut File::open(path)?, out)?;
        out.write_all(padding(meta.len()))?;
    } else if meta.is_symlink() {
        let target = fs::read_link(path)?;
        check_link(&target, depth)?;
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
