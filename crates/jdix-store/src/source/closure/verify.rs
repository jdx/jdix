//! Check an installed object against its NAR hash while indexing its tree.
use super::{ClosureSize, Node};
use crate::dirs::within;
use crate::nar::{MAGIC, MAX_DEPTH, MAX_SOURCE_NODES, invalid, padding, write_string};
use crate::source::{MAX_PATH, MAX_PATH_BYTES};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, readlinkat, statat};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

// A path swapped for a FIFO or a link must neither block nor redirect a read.
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);

pub(super) fn open_file(path: &Path) -> io::Result<File> {
    let file = File::from(open(path, READ, Mode::empty())?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("closure file changed type"));
    }
    Ok(file)
}

/// Index the object at `root`, a directory or a regular file, and measure
/// it. The index describes exactly the bytes that `nar_hash` covers, so
/// later changes on disk cannot alter an answer that comes from it. Stops
/// with `QuotaExceeded` at the first entry over `max`, and before it reads a
/// file that does not fit in the bytes left.
pub(super) fn index(
    root: &Path,
    nar_hash: &str,
    max: ClosureSize,
) -> io::Result<(Node, ClosureSize)> {
    let below_root = max
        .entries
        .checked_sub(1)
        .ok_or(io::ErrorKind::QuotaExceeded)?;
    if std::fs::symlink_metadata(root)?.is_symlink() {
        return Err(invalid("closure object is a symlink"));
    }
    let mut file = File::from(open(root, READ, Mode::empty())?);
    let entries = below_root.min(MAX_SOURCE_NODES);
    let mut walk = Walk {
        out: Hasher {
            hash: Sha256::new(),
            left: max.bytes,
        },
        entries,
        over: match below_root < MAX_SOURCE_NODES {
            true => || io::ErrorKind::QuotaExceeded.into(),
            false => limit,
        },
        names: MAX_PATH_BYTES,
    };
    write_string(&mut walk.out, MAGIC)?;
    let node = if file.metadata()?.is_dir() {
        walk.directory(&mut file, 0)?
    } else {
        walk.regular(file)?
    };
    let mut actual = String::from("sha256:");
    crate::identity::append_nix32(&mut actual, &walk.out.hash.finalize());
    if actual != nar_hash {
        return Err(io::Error::other(
            "the object no longer matches its NAR hash",
        ));
    }
    let size = ClosureSize {
        entries: 1 + entries - walk.entries,
        bytes: max.bytes - walk.out.left,
    };
    Ok((node, size))
}

struct Hasher {
    hash: Sha256,
    // Bytes that can still follow.
    left: u64,
}

impl Hasher {
    fn room(&self, len: u64) -> io::Result<u64> {
        self.left
            .checked_sub(len)
            .ok_or_else(|| io::ErrorKind::QuotaExceeded.into())
    }
}

impl Write for Hasher {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.left = self.room(bytes.len() as u64)?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Walk {
    out: Hasher,
    entries: usize,
    // The error for one entry too many.
    over: fn() -> io::Error,
    names: usize,
}

impl Walk {
    fn directory(&mut self, dir: &mut File, depth: usize) -> io::Result<Node> {
        let mut names = Vec::new();
        for item in Dir::read_from(&*dir)? {
            let item = item?;
            let name = item.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            if depth >= MAX_DEPTH {
                return Err(limit());
            }
            self.entries = self.entries.checked_sub(1).ok_or_else(self.over)?;
            self.names = self.names.checked_sub(name.len()).ok_or_else(limit)?;
            names.push(name.to_vec());
        }
        names.sort_unstable();
        self.tokens(&[b"(", b"type", b"directory"])?;
        let mut children = BTreeMap::new();
        for raw in names {
            let name = OsStr::from_bytes(&raw);
            self.tokens(&[b"entry", b"(", b"name", &raw, b"node"])?;
            let stat = statat(&*dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let node = match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let flags = READ | OFlags::DIRECTORY;
                    let child = File::from(openat(&*dir, name, flags, Mode::empty())?);
                    within(dir, child, |child| self.directory(child, depth + 1))?
                }
                FileType::RegularFile => {
                    self.regular(File::from(openat(&*dir, name, READ, Mode::empty())?))?
                }
                FileType::Symlink => {
                    let target = readlinkat(&*dir, name, Vec::new())?.into_bytes();
                    if target.len() > MAX_PATH {
                        return Err(limit());
                    }
                    self.names = self.names.checked_sub(target.len()).ok_or_else(limit)?;
                    self.tokens(&[b"(", b"type", b"symlink", b"target", &target, b")"])?;
                    Node::Symlink(target.into())
                }
                _ => return Err(io::Error::other("unsupported closure file type")),
            };
            self.tokens(&[b")"])?;
            children.insert(raw.into(), node);
        }
        self.tokens(&[b")"])?;
        Ok(Node::Directory(children))
    }

    fn regular(&mut self, mut file: File) -> io::Result<Node> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("closure file changed type"));
        }
        self.tokens(&[b"(", b"type", b"regular"])?;
        if meta.permissions().mode() & 0o100 != 0 {
            self.tokens(&[b"executable", b""])?;
        }
        self.tokens(&[b"contents"])?;
        let len = meta.len();
        self.out.room(len)?;
        self.out.write_all(&len.to_le_bytes())?;
        let mut contents = Sha256::new();
        let mut left = len;
        let mut buffer = [0; 32 << 10];
        while left > 0 {
            let max = buffer.len().min(left.try_into().unwrap_or(usize::MAX));
            let read = file.read(&mut buffer[..max])?;
            if read == 0 {
                return Err(io::Error::other("closure file changed size"));
            }
            self.out.write_all(&buffer[..read])?;
            contents.update(&buffer[..read]);
            left -= read as u64;
        }
        self.out.write_all(padding(len))?;
        self.tokens(&[b")"])?;
        Ok(Node::Regular {
            len,
            sha256: contents.finalize().into(),
        })
    }

    fn tokens(&mut self, tokens: &[&[u8]]) -> io::Result<()> {
        tokens
            .iter()
            .try_for_each(|token| write_string(&mut self.out, token))
    }
}

fn limit() -> io::Error {
    io::Error::other("the object exceeds the NAR limits")
}
