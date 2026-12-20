//! Parse commits and serialize a Git tree as the NAR Nix's git fetcher
//! hashes for it.

use super::invalid;
use super::pack::{Kind, Objects, Oid};
use std::io;

pub(super) struct Commit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    /// Committer time in seconds since the epoch.
    pub time: u64,
}

pub(super) fn hex_id(hex: &[u8]) -> Option<Oid> {
    let mut id = [0; 20];
    (hex.len() == 40
        && hex
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
    .then(|| hex::decode_to_slice(hex, &mut id).ok())
    .flatten()
    .map(|()| id)
}

/// Read the target object ID from an annotated tag's headers.
pub(super) fn peel_tag(data: &[u8]) -> io::Result<Oid> {
    let bad = || invalid("invalid git tag");
    let mut headers = data
        .split(|&b| b == b'\n')
        .take_while(|line| !line.is_empty());
    let target = headers
        .next()
        .and_then(|line| line.strip_prefix(b"object "))
        .and_then(hex_id)
        .ok_or_else(bad)?;
    let kind = headers
        .next()
        .and_then(|line| line.strip_prefix(b"type "))
        .ok_or_else(bad)?;
    if !matches!(kind, b"commit" | b"tag") {
        return Err(invalid("git tag does not point to a commit"));
    }
    Ok(target)
}

/// Read the tree, parents and committer time from a commit's headers.
pub(super) fn commit(data: &[u8]) -> io::Result<Commit> {
    let bad = || invalid("invalid git commit");
    let headers = data
        .split(|&b| b == b'\n')
        .take_while(|line| !line.is_empty());
    let mut tree = None;
    let mut parents = Vec::new();
    let mut time = None;
    for (index, line) in headers.enumerate() {
        if let Some(hex) = line.strip_prefix(b"tree ") {
            if index != 0 {
                return Err(bad());
            }
            tree = Some(hex_id(hex).ok_or_else(bad)?);
        } else if let Some(hex) = line.strip_prefix(b"parent ") {
            parents.push(hex_id(hex).ok_or_else(bad)?);
        } else if let Some(identity) = line.strip_prefix(b"committer ") {
            if time.is_some() {
                return Err(bad());
            }
            // "Name <email> <seconds> <zone>"
            let after = identity
                .iter()
                .rposition(|&b| b == b'>')
                .map(|end| &identity[end + 1..])
                .ok_or_else(bad)?;
            let seconds = after
                .split(|&b| b == b' ')
                .find(|part| !part.is_empty())
                .ok_or_else(bad)?;
            time = Some(
                std::str::from_utf8(seconds)
                    .ok()
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(bad)?,
            );
        }
    }
    Ok(Commit {
        tree: tree.ok_or_else(bad)?,
        parents,
        time: time.ok_or_else(bad)?,
    })
}

/// Size and node limits for one serialized tree.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub bytes: usize,
    pub entries: usize,
}

pub(super) enum Node {
    Directory(Oid),
    // Nix exposes a submodule as an empty directory when it does not fetch
    // submodules. The ID is the gitlink's commit.
    Submodule(Oid),
    Regular(Oid, bool),
    Symlink(Oid),
}

// Deeper trees are rejected by the NAR decoder anyway. This bounds recursion.
const MAX_DEPTH: usize = 256;

/// Serialize `tree` as a canonical NAR, as Nix 2.36 does for a git input
/// without submodules. There is no `.git` directory, entries are sorted by
/// raw name bytes and modes are normalized as libgit2 reads them: any
/// execute bit makes an executable file, `120000` a symlink whose target is
/// the blob and `160000` an empty directory. Return the NAR and its node
/// count, including the root.
pub(super) fn nar(objects: &Objects, tree: &Oid, limits: Limits) -> io::Result<(Vec<u8>, usize)> {
    nar_checked(objects, tree, limits, false)
}

/// Like [nar], failing with [io::ErrorKind::Unsupported] on any `160000`
/// gitlink when `forbid_submodules` is set.
pub(super) fn nar_checked(
    objects: &Objects,
    tree: &Oid,
    limits: Limits,
    forbid_submodules: bool,
) -> io::Result<(Vec<u8>, usize)> {
    let mut writer = Writer {
        objects,
        out: Vec::new(),
        entries: 0,
        limits,
        forbid_submodules,
    };
    writer.string(b"nix-archive-1")?;
    writer.charge(1)?;
    writer.node(&Node::Directory(*tree), 0)?;
    Ok((writer.out, writer.entries))
}

struct Writer<'a> {
    objects: &'a Objects,
    out: Vec<u8>,
    entries: usize,
    limits: Limits,
    forbid_submodules: bool,
}

impl<'a> Writer<'a> {
    fn string(&mut self, bytes: &[u8]) -> io::Result<()> {
        let padded = bytes.len().next_multiple_of(8);
        if self.out.len() + 8 + padded > self.limits.bytes {
            return Err(invalid("source archive exceeds size limit"));
        }
        self.out
            .extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        self.out.extend_from_slice(bytes);
        self.out.resize(self.out.len() + padded - bytes.len(), 0);
        Ok(())
    }

    fn strings(&mut self, tokens: &[&[u8]]) -> io::Result<()> {
        tokens.iter().try_for_each(|token| self.string(token))
    }

    fn object(&self, id: &Oid, kind: Kind) -> io::Result<&'a [u8]> {
        match self.objects.get(id) {
            Some((found, data)) if found == kind => Ok(data),
            Some(_) => Err(invalid("git tree entry has the wrong object type")),
            None => Err(invalid("git pack is missing a tree object")),
        }
    }

    fn charge(&mut self, nodes: usize) -> io::Result<()> {
        self.entries += nodes;
        if self.entries > self.limits.entries {
            return Err(invalid("source archive exceeds entry limit"));
        }
        Ok(())
    }

    // The caller has already charged this node.
    fn node(&mut self, node: &Node, depth: usize) -> io::Result<()> {
        match node {
            Node::Regular(id, executable) => {
                let contents = self.object(id, Kind::Blob)?;
                self.strings(&[b"(", b"type", b"regular"])?;
                if *executable {
                    self.strings(&[b"executable", b""])?;
                }
                self.strings(&[b"contents", contents, b")"])
            }
            Node::Symlink(id) => {
                let target = self.object(id, Kind::Blob)?;
                self.strings(&[b"(", b"type", b"symlink", b"target", target, b")"])
            }
            Node::Submodule(_) if self.forbid_submodules => {
                Err(super::unsupported("fetchgit submodules are unsupported"))
            }
            Node::Submodule(_) => self.strings(&[b"(", b"type", b"directory", b")"]),
            Node::Directory(id) => {
                if depth > MAX_DEPTH {
                    return Err(invalid("git tree is too deep"));
                }
                // Charge every child as soon as it is parsed, so the lists
                // held by all ancestors together stay within the budget.
                // Parsing stops once a tree exceeds what remains.
                let remaining = self.limits.entries - self.entries;
                let mut children = entries(self.object(id, Kind::Tree)?, remaining)?;
                self.charge(children.len())?;
                children.sort_by(|a, b| a.0.cmp(b.0));
                if children.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                    return Err(invalid("duplicate git tree entry"));
                }
                self.strings(&[b"(", b"type", b"directory"])?;
                for (name, child) in children {
                    self.strings(&[b"entry", b"(", b"name", name, b"node"])?;
                    self.node(&child, depth + 1)?;
                    self.string(b")")?;
                }
                self.string(b")")
            }
        }
    }
}

// Parse "<octal mode> <name>\0<20-byte id>" entries.
pub(super) fn entries(mut data: &[u8], max: usize) -> io::Result<Vec<(&[u8], Node)>> {
    let bad = || invalid("invalid git tree");
    let mut out = Vec::new();
    while !data.is_empty() {
        if out.len() == max {
            return Err(invalid("source archive exceeds entry limit"));
        }
        let space = data.iter().position(|&b| b == b' ').ok_or_else(bad)?;
        let digits = &data[..space];
        if digits.is_empty()
            || digits.len() > 7
            || !digits.iter().all(|b| (b'0'..=b'7').contains(b))
        {
            return Err(bad());
        }
        let mode = digits
            .iter()
            .fold(0u32, |mode, digit| mode * 8 + (digit - b'0') as u32);
        let rest = &data[space + 1..];
        let nul = rest.iter().position(|&b| b == 0).ok_or_else(bad)?;
        let name = &rest[..nul];
        if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') {
            return Err(bad());
        }
        let (id, rest) = rest[nul + 1..].split_first_chunk::<20>().ok_or_else(bad)?;
        // libgit2's normalize_filemode, which Nix's accessor sees.
        let node = match mode & 0o170000 {
            0o040000 => Node::Directory(*id),
            _ if mode & 0o111 != 0 => Node::Regular(*id, true),
            0o160000 => Node::Submodule(*id),
            0o120000 => Node::Symlink(*id),
            _ => Node::Regular(*id, false),
        };
        out.push((name, node));
        data = rest;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_parsing_at_the_entry_budget() {
        let mut data = Vec::new();
        for name in ["a", "b", "c"] {
            data.extend_from_slice(format!("100644 {name}\0").as_bytes());
            data.extend_from_slice(&[0; 20]);
        }
        assert_eq!(entries(&data, 3).unwrap().len(), 3);
        let err = entries(&data, 2).err().unwrap();
        assert_eq!(err.to_string(), "source archive exceeds entry limit");
    }

    #[test]
    fn peels_commit_and_nested_tags_only() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let commit_tag = format!("object {id}\ntype commit\ntag v1.0\n\nrelease\n");
        assert_eq!(
            peel_tag(commit_tag.as_bytes()).unwrap(),
            hex_id(id.as_bytes()).unwrap()
        );
        let nested_tag = format!("object {id}\ntype tag\ntag v1.0\n\nnested\n");
        assert_eq!(
            peel_tag(nested_tag.as_bytes()).unwrap(),
            hex_id(id.as_bytes()).unwrap()
        );
        let blob_tag = format!("object {id}\ntype blob\ntag v1.0\n\nnot a commit\n");
        assert_eq!(
            peel_tag(blob_tag.as_bytes()).unwrap_err().to_string(),
            "git tag does not point to a commit"
        );
        assert!(peel_tag(b"not a tag\n").is_err());
    }
}
