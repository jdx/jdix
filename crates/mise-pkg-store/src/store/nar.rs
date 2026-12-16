//! [Nix Archive format](https://nix.dev/manual/nix/latest/protocols/nix-archive)
use super::{Stage, invalid};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

const MAGIC: &[u8] = b"nix-archive-1";
const MAX_NODES: usize = 100_000;
pub(super) const MAX_DEPTH: usize = 64;

fn padding(len: u64) -> &'static [u8] {
    &[0; 8][..(len.wrapping_neg() % 8) as usize]
}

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

struct Archive<R> {
    input: R,
    remaining: usize,
}

const FILE_ROOT: &str = "file";
pub(super) const FILE_SUFFIX_LEN: usize = 1 + FILE_ROOT.len();

pub(super) fn extract(
    input: impl Read,
    store: &Path,
    basename_len: usize,
    directories: &mut Vec<PathBuf>,
) -> io::Result<(Stage, PathBuf)> {
    let mut archive = Archive {
        input,
        remaining: MAX_NODES,
    };
    archive.expect(MAGIC)?;
    let kind = archive.kind()?;
    // Match the final path length so every staged descendant also fits after
    // rename. Directory roots fill the staging directory itself, avoiding a
    // change to read-only "..". A file root needs room for an extra component.
    let suffix_len = match kind.as_slice() {
        b"regular" => FILE_SUFFIX_LEN,
        b"directory" => 0,
        _ => return Err(invalid("unsupported NAR root")),
    };
    let stage = Stage::new(store, basename_len - suffix_len)?;
    let tree = if kind == b"regular" {
        stage.dir.path().join(FILE_ROOT)
    } else {
        stage.dir.path().to_owned()
    };
    archive.node(&kind, &tree, 0, directories)?;
    if archive.input.read(&mut [0])? != 0 {
        return Err(invalid("trailing NAR data"));
    }
    Ok((stage, tree))
}

impl<R: Read> Archive<R> {
    fn length(&mut self) -> io::Result<u64> {
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn pad(&mut self, len: u64) -> io::Result<()> {
        let expected = padding(len);
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes[..expected.len()])?;
        if bytes != [0; 8] {
            return Err(invalid("nonzero NAR padding"));
        }
        Ok(())
    }

    fn string(&mut self, max: u64) -> io::Result<Vec<u8>> {
        let len = self.length()?;
        if len > max {
            return Err(invalid("oversized NAR string"));
        }
        let mut bytes = vec![0; len as usize];
        self.input.read_exact(&mut bytes)?;
        self.pad(len)?;
        Ok(bytes)
    }

    fn expect(&mut self, token: &[u8]) -> io::Result<()> {
        if self.string(16)? != token {
            return Err(invalid("unexpected NAR token"));
        }
        Ok(())
    }

    fn kind(&mut self) -> io::Result<Vec<u8>> {
        self.expect(b"(")?;
        self.expect(b"type")?;
        self.string(16)
    }

    fn node(
        &mut self,
        kind: &[u8],
        path: &Path,
        depth: usize,
        dirs: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH || self.remaining == 0 {
            return Err(invalid("NAR tree exceeds limits"));
        }
        self.remaining -= 1;
        match kind {
            b"directory" => {
                if depth > 0 {
                    fs::create_dir(path)?;
                }
                let mut previous = Vec::new();
                loop {
                    match self.string(16)?.as_slice() {
                        b")" => break,
                        b"entry" => {}
                        _ => return Err(invalid("expected NAR directory entry")),
                    }
                    self.expect(b"(")?;
                    self.expect(b"name")?;
                    let name = self.string(255)?;
                    if name <= previous
                        || matches!(name.as_slice(), b"." | b"..")
                        || name.contains(&b'/')
                        || name.contains(&0)
                    {
                        return Err(invalid("unsafe or unordered NAR entry"));
                    }
                    self.expect(b"node")?;
                    let kind = self.kind()?;
                    self.node(&kind, &path.join(OsStr::from_bytes(&name)), depth + 1, dirs)?;
                    self.expect(b")")?;
                    previous = name;
                }
                dirs.push(path.to_owned());
                return Ok(());
            }
            b"regular" => {
                let mode = match self.string(16)?.as_slice() {
                    b"executable" => {
                        self.expect(b"")?;
                        self.expect(b"contents")?;
                        0o555
                    }
                    b"contents" => 0o444,
                    _ => return Err(invalid("invalid NAR regular file")),
                };
                let len = self.length()?;
                let mut file = File::create_new(path)?;
                if io::copy(&mut self.input.by_ref().take(len), &mut file)? != len {
                    return Err(invalid("truncated NAR file"));
                }
                self.pad(len)?;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
                file.sync_all()?;
            }
            b"symlink" => {
                self.expect(b"target")?;
                let bytes = self.string(4096)?;
                let target = Path::new(OsStr::from_bytes(&bytes));
                check_link(target, depth)?;
                symlink(target, path)?;
            }
            _ => return Err(invalid("unknown NAR node type")),
        }
        self.expect(b")")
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
