//! Convert a downloaded source tarball into the NAR that Nix hashes for a
//! locked `github`, `gitlab` or `tarball` input. Extraction happens in memory.
//! No host path is created, read or followed.

use super::{MAX_PATH, VerifiedSource, invalid};
use crate::nar::{self, MAGIC, MAX_DEPTH, write_string};
use flate2::read::MultiGzDecoder;
use lzma_rust2::XzReader;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry as Slot;
use std::io::{self, Read, Write};

/// Per-archive budgets. Both are capped at the store's own limits: 256 MiB
/// of NAR bytes and 100,000 entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TarballLimits {
    /// Maximum size of the resulting uncompressed NAR.
    pub nar_bytes: usize,
    /// Maximum number of nodes in the stripped tree, including its root.
    pub entries: usize,
}

impl Default for TarballLimits {
    /// The single-source limits of [VerifiedSource::verify]: 64 MiB and
    /// 100,000 entries.
    fn default() -> Self {
        Self {
            nar_bytes: super::MAX_NAR,
            entries: nar::MAX_NODES,
        }
    }
}

/// A canonical NAR that matched its pinned `narHash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarballNar {
    /// The complete, uncompressed archive. Pass it to [VerifiedSource::verify].
    pub nar: Vec<u8>,
    /// Nodes in the archive, including the root directory.
    pub entries: usize,
}

/// Unpack a gzip, xz or uncompressed tar archive and serialize it as a NAR
/// the way Nix's tarball fetchers do. Return it only if its SHA-256 matches
/// the caller-pinned SRI `nar_hash`.
///
/// As in current Nix, a lone top-level directory becomes the root. Otherwise,
/// including for a lone file, the archive root itself is kept. Directories
/// are sorted by raw name bytes. The owner-executable bit
/// is the only mode kept. Symlinks stay symlinks with their exact target and
/// are never followed. A hard link becomes a copy of an earlier regular file
/// in the same archive. PAX global headers are ignored.
///
/// Absolute paths, `..`, duplicate non-directory entries, entries below a
/// file or symlink, hard links to anything else and device, FIFO or sparse
/// entries are rejected. Unknown compression formats fail with
/// [io::ErrorKind::Unsupported]. Bound the compressed transfer separately.
pub fn nar_from_tarball(
    archive: &[u8],
    nar_hash: &str,
    limits: TarballLimits,
) -> io::Result<TarballNar> {
    let limits = TarballLimits {
        nar_bytes: limits.nar_bytes.min(super::LargeSource::MAX_NAR),
        entries: limits.entries.min(nar::MAX_NODES),
    };
    let decoded = Bounded {
        inner: decompress(archive)?,
        // Content is charged against the NAR budget. Headers, extension
        // records and padding take at most a few blocks per entry.
        remaining: limits
            .nar_bytes
            .saturating_add(limits.entries.saturating_mul(4 << 10))
            .saturating_add(64 << 10),
    };
    let mut tree = Tree {
        // Counted separately if it becomes the result's root.
        root: BTreeMap::new(),
        entries: 0,
        content: 0,
        limits,
    };
    let mut tar = tar::Archive::new(decoded);
    for entry in tar.entries()? {
        tree.add(entry?)?;
    }
    drop(tar);
    let mut entries = tree.entries;
    let mut top = std::mem::take(&mut tree.root);
    let root = match top.pop_first() {
        Some((_, Node::Directory(root))) if top.is_empty() => root,
        first => {
            if let Some((name, node)) = first {
                top.insert(name, node);
            }
            // The archive root is an additional node.
            entries += 1;
            if entries > limits.entries {
                return Err(invalid("source archive exceeds entry limit"));
            }
            top
        }
    };
    let mut out = Limited {
        bytes: Vec::new(),
        max: limits.nar_bytes,
    };
    write_string(&mut out, MAGIC)?;
    encode(&mut out, &Node::Directory(root))?;
    let nar = out.bytes;
    // Authenticate the exact bytes and re-check them with the shared decoder.
    VerifiedSource::verify_bounded(&nar, nar_hash, limits.nar_bytes, nar.len())?;
    Ok(TarballNar { nar, entries })
}

const XZ_MEMORY_KIB: u32 = 96 << 10;

fn decompress<'a>(archive: &'a [u8]) -> io::Result<Box<dyn Read + 'a>> {
    Ok(match archive {
        [0x1f, 0x8b, ..] => Box::new(MultiGzDecoder::new(archive)),
        // Check each block's dictionary before allocating it. 96 MiB covers
        // the 64 MiB dictionary of `xz -9`.
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => {
            Box::new(XzReader::new_mem_limit(archive, true, XZ_MEMORY_KIB))
        }
        _ if archive.get(257..262) == Some(b"ustar") => Box::new(archive),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported source archive format",
            ));
        }
    })
}

// Fail, rather than truncate, once the decompressed stream exceeds its bound.
struct Bounded<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return match self.inner.read(&mut [0])? {
                0 => Ok(0),
                _ => Err(invalid("decompressed source archive exceeds limit")),
            };
        }
        let len = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..len])?;
        self.remaining -= read;
        Ok(read)
    }
}

struct Limited {
    bytes: Vec<u8>,
    max: usize,
}

impl Write for Limited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > self.max {
            return Err(invalid("source NAR exceeds size limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Node {
    Directory(BTreeMap<Vec<u8>, Node>),
    Regular { executable: bool, contents: Vec<u8> },
    Symlink(Vec<u8>),
}

struct Tree {
    root: BTreeMap<Vec<u8>, Node>,
    entries: usize,
    content: usize,
    limits: TarballLimits,
}

impl Tree {
    fn add<R: Read>(&mut self, mut entry: tar::Entry<'_, R>) -> io::Result<()> {
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            return Ok(());
        }
        let path = entry.path_bytes().into_owned();
        let parts = components(&path)?;
        let node = match kind {
            tar::EntryType::Directory => Node::Directory(BTreeMap::new()),
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let executable = entry.header().mode()? & 0o100 != 0;
                let size = usize::try_from(entry.size())
                    .map_err(|_| invalid("source NAR exceeds size limit"))?;
                self.charge(size)?;
                let mut contents = Vec::with_capacity(size);
                entry.read_to_end(&mut contents)?;
                if contents.len() != size {
                    return Err(invalid("truncated source archive file"));
                }
                Node::Regular {
                    executable,
                    contents,
                }
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| invalid("missing source archive link target"))?;
                if target.is_empty() || target.len() > MAX_PATH || target.contains(&0) {
                    return Err(invalid("invalid source archive link target"));
                }
                Node::Symlink(target.into_owned())
            }
            tar::EntryType::Link => {
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| invalid("missing source archive link target"))?;
                let (executable, contents) = match self.lookup(&components(&target)?) {
                    Some(Node::Regular {
                        executable,
                        contents,
                    }) => (*executable, contents.clone()),
                    _ => return Err(invalid("hard link outside the source archive")),
                };
                self.charge(contents.len())?;
                Node::Regular {
                    executable,
                    contents,
                }
            }
            _ => return Err(invalid("unsupported source archive entry type")),
        };
        self.insert(&parts, node)
    }

    fn charge(&mut self, len: usize) -> io::Result<()> {
        self.content = self
            .content
            .checked_add(len)
            .filter(|total| *total <= self.limits.nar_bytes)
            .ok_or_else(|| invalid("source NAR exceeds size limit"))?;
        Ok(())
    }

    fn lookup(&self, parts: &[&[u8]]) -> Option<&Node> {
        let (name, parents) = parts.split_last()?;
        let mut dir = &self.root;
        for part in parents {
            match dir.get(*part)? {
                Node::Directory(children) => dir = children,
                _ => return None,
            }
        }
        dir.get(*name)
    }

    fn insert(&mut self, parts: &[&[u8]], node: Node) -> io::Result<()> {
        let Some((name, parents)) = parts.split_last() else {
            // The archive's own "./" entry.
            return match node {
                Node::Directory(_) => Ok(()),
                _ => Err(invalid("invalid source archive path")),
            };
        };
        // The top-level directory is stripped, so allow one extra level.
        if parts.len() > MAX_DEPTH + 1 {
            return Err(invalid("source archive exceeds depth limit"));
        }
        let max = self.limits.entries;
        let entries = &mut self.entries;
        let mut count = || {
            *entries += 1;
            if *entries > max {
                return Err(invalid("source archive exceeds entry limit"));
            }
            Ok(())
        };
        let mut dir = &mut self.root;
        for part in parents {
            let child = match dir.entry(part.to_vec()) {
                Slot::Vacant(slot) => {
                    count()?;
                    slot.insert(Node::Directory(BTreeMap::new()))
                }
                Slot::Occupied(slot) => slot.into_mut(),
            };
            match child {
                Node::Directory(children) => dir = children,
                _ => return Err(invalid("source archive path below a non-directory")),
            }
        }
        match dir.entry(name.to_vec()) {
            Slot::Vacant(slot) => {
                count()?;
                slot.insert(node);
                Ok(())
            }
            Slot::Occupied(slot) => match (slot.get(), node) {
                (Node::Directory(_), Node::Directory(_)) => Ok(()),
                _ => Err(invalid("duplicate source archive entry")),
            },
        }
    }
}

// Split a raw archive path. Leading "./" and repeated or trailing slashes are
// inert. Absolute paths and parent references are rejected.
fn components(path: &[u8]) -> io::Result<Vec<&[u8]>> {
    if path.first() == Some(&b'/') || path.len() > MAX_PATH {
        return Err(invalid("invalid source archive path"));
    }
    let mut parts = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return Err(invalid("source archive path traversal")),
            _ if part.len() > 255 || part.contains(&0) => {
                return Err(invalid("invalid source archive path"));
            }
            _ => parts.push(part),
        }
    }
    Ok(parts)
}

fn encode(out: &mut Limited, node: &Node) -> io::Result<()> {
    write_string(out, b"(")?;
    write_string(out, b"type")?;
    match node {
        Node::Directory(children) => {
            write_string(out, b"directory")?;
            for (name, child) in children {
                write_string(out, b"entry")?;
                write_string(out, b"(")?;
                write_string(out, b"name")?;
                write_string(out, name)?;
                write_string(out, b"node")?;
                encode(out, child)?;
                write_string(out, b")")?;
            }
        }
        Node::Regular {
            executable,
            contents,
        } => {
            write_string(out, b"regular")?;
            if *executable {
                write_string(out, b"executable")?;
                write_string(out, b"")?;
            }
            write_string(out, b"contents")?;
            write_string(out, contents)?;
        }
        Node::Symlink(target) => {
            write_string(out, b"symlink")?;
            write_string(out, b"target")?;
            write_string(out, target)?;
        }
    }
    write_string(out, b")")
}

#[cfg(test)]
mod tests;
