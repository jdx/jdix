//! Fetch one locked commit over Git's smart HTTP protocol, version 2
//! (gitprotocol-http and gitprotocol-v2), through the caller's transport.
//! No `git` binary, SSH or local repository is involved.

use super::Request;
use crate::BuildError;
use mise_pkg_store::source::{PinnedArchive, TarballLimits};
use std::collections::HashSet;
use std::io::{self, Read};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod demand;
mod pack;
mod pkt;
mod tree;

use pack::{Kind, Objects, Oid};
use pkt::{Packet, Reader};

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

/// The locked fields of a `git` node.
pub(super) struct Pin<'a> {
    pub url: &'a str,
    pub rev: &'a str,
    pub last_modified: Option<u64>,
    pub rev_count: Option<u64>,
}

// The v2 capability advertisement is a few lines. A server answering with a
// version 0 ref list is rejected after its first line.
const MAX_ADVERTISEMENT: usize = 1 << 20;
// Commit history for a locked revCount: a commit-only pack via
// `filter tree:0`, or the whole history when the server cannot filter.
const MAX_HISTORY_TRANSFER: usize = 128 << 20;
const MAX_HISTORY_INFLATED: usize = 512 << 20;
const MAX_HISTORY_OBJECTS: usize = 2_000_000;

const UPLOAD_PACK_HEADERS: [(&str, &str); 3] = [
    ("Content-Type", "application/x-git-upload-pack-request"),
    ("Accept", "application/x-git-upload-pack-result"),
    ("Git-Protocol", "version=2"),
];

struct Capabilities {
    shallow: bool,
    filter: bool,
    object_format: bool,
}

#[derive(Clone, Copy)]
struct Fetch {
    deepen: bool,
    filter_trees: bool,
    max_transfer: usize,
    limits: pack::Limits,
}

impl Fetch {
    fn snapshot(deepen: bool, limits: TarballLimits, max_transfer: usize) -> Self {
        Self {
            deepen,
            filter_trees: false,
            max_transfer,
            limits: pack::Limits {
                // At most one tree or blob per node, plus the commit.
                objects: limits.entries.saturating_add(1),
                inflated: limits.nar_bytes.saturating_mul(2).saturating_add(16 << 20),
            },
        }
    }
}

/// Fetch `pin.rev`, serialize its tree as a NAR and return it only if it
/// matches `nar_hash`, together with its node count. A locked
/// `lastModified` and `revCount` must match the fetched commit.
pub(super) fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    pin: &Pin<'_>,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), BuildError> {
    let fail = |e| failure(label, e);
    let rev = tree::hex_id(pin.rev.as_bytes())
        .ok_or_else(|| BuildError::Invalid(format!("source node {label:?}: invalid git rev")))?;
    let remote = Remote::connect(send, pin.url, label)?;
    let caps = &remote.caps;
    let mut upload = |fetch: Fetch| -> Result<io::Result<Objects>, BuildError> {
        let response = remote.upload(send, rev, fetch)?;
        Ok(packfile(&response).and_then(|pack| pack::parse(&pack, fetch.limits)))
    };

    // A compressed pack can exceed the NAR through headers and
    // incompressible content, as for tarballs.
    let tree_fetch = Fetch::snapshot(
        caps.shallow,
        limits,
        limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20),
    );
    let objects = upload(tree_fetch)?.map_err(fail)?;
    let (archive, entries, _) = verify_tree(
        &objects,
        rev,
        pin.last_modified,
        Some(nar_hash),
        limits,
        label,
    )?;
    // Without shallow support, the tree fetch already holds the history.
    let counted = (pin.rev_count.is_some() && !tree_fetch.deepen)
        .then(|| rev_count(&objects, rev))
        .transpose()
        .map_err(fail)?;
    drop(objects);

    if let Some(locked) = pin.rev_count {
        let count = match counted {
            Some(count) => count,
            None => {
                let history = |filter_trees| Fetch {
                    deepen: false,
                    filter_trees,
                    max_transfer: MAX_HISTORY_TRANSFER,
                    limits: pack::Limits {
                        objects: MAX_HISTORY_OBJECTS,
                        inflated: MAX_HISTORY_INFLATED,
                    },
                };
                let objects = match upload(history(caps.filter))? {
                    Ok(objects) => objects,
                    // A server can advertise `filter` and still refuse tree
                    // filters. It reports that as an error packet.
                    Err(err) if caps.filter && err.kind() == io::ErrorKind::Other => {
                        upload(history(false))?.map_err(fail)?
                    }
                    Err(err) => return Err(fail(err)),
                };
                rev_count(&objects, rev).map_err(fail)?
            }
        };
        if count != locked {
            return Err(BuildError::Invalid(format!(
                "source node {label:?}: revCount mismatch: locked {locked}, history has {count}"
            )));
        }
    }
    Ok((archive, entries))
}

fn failure(label: &str, err: io::Error) -> BuildError {
    let message = format!("source node {label:?}: {err}");
    match err.kind() {
        io::ErrorKind::Unsupported => BuildError::Unsupported(message),
        _ => BuildError::Invalid(message),
    }
}

struct Remote<'a> {
    label: &'a str,
    caps: Capabilities,
    upload_url: String,
}

impl<'a> Remote<'a> {
    fn connect<R: Read>(
        send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
        url: &str,
        label: &'a str,
    ) -> Result<Self, BuildError> {
        let base = url.trim_end_matches('/');
        let refs_url = format!("{base}/info/refs?service=git-upload-pack");
        let advertisement = transfer(
            send,
            &Request {
                url: &refs_url,
                headers: &[("Git-Protocol", "version=2")],
                body: None,
            },
            MAX_ADVERTISEMENT,
            label,
        )?;
        let caps = capabilities(&advertisement).map_err(|e| failure(label, e))?;
        let upload_url = format!("{base}/git-upload-pack");
        Ok(Self {
            label,
            caps,
            upload_url,
        })
    }

    // Keep transport errors separate from protocol refusals so a server
    // refusing a history filter never masks a budget or transport failure.
    fn upload<R: Read>(
        &self,
        send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
        rev: Oid,
        fetch: Fetch,
    ) -> Result<Vec<u8>, BuildError> {
        let body = request(&self.caps, &rev, fetch);
        transfer(
            send,
            &Request {
                url: &self.upload_url,
                headers: &UPLOAD_PACK_HEADERS,
                body: Some(&body),
            },
            fetch.max_transfer,
            self.label,
        )
    }
}

/// Fetch one shallow snapshot of `rev`, as Nix's git fetcher does for
/// `fetchTree { type = "git"; shallow = true; }`. The commit ID authenticates
/// the tree. Without `nar_hash`, return the hash computed from that tree.
/// Also returns the commit's committer time.
pub(super) fn snapshot<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    rev: &str,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, String, u64), BuildError> {
    let rev = tree::hex_id(rev.as_bytes())
        .ok_or_else(|| BuildError::Invalid(format!("{label}: invalid git rev")))?;
    let remote = Remote::connect(send, url, label)?;
    if !remote.caps.shallow {
        return Err(BuildError::Unsupported(
            "Git server does not support shallow fetch".into(),
        ));
    }
    let fetch = Fetch::snapshot(
        true,
        limits,
        limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20),
    );
    let response = remote.upload(send, rev, fetch)?;
    let objects = packfile(&response)
        .and_then(|pack| pack::parse(&pack, fetch.limits))
        .map_err(|e| failure(label, e))?;
    let (archive, _, time) = verify_tree(&objects, rev, None, nar_hash, limits, label)?;
    let hash = match nar_hash {
        Some(hash) => hash.to_owned(),
        None => mise_pkg_store::source::nar_hash(&archive.nar()?),
    };
    Ok((archive, hash, time))
}

fn verify_tree(
    objects: &Objects,
    rev: Oid,
    last_modified: Option<u64>,
    nar_hash: Option<&str>,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize, u64), BuildError> {
    let fail = |e| failure(label, e);
    let commit = match objects.get(&rev) {
        Some((Kind::Commit, data)) => tree::commit(data).map_err(fail)?,
        Some(_) => return Err(fail(invalid("git rev is not a commit"))),
        None => return Err(fail(invalid("git pack does not contain the locked rev"))),
    };
    if last_modified.is_some_and(|time| time != commit.time) {
        return Err(BuildError::Invalid(format!(
            "source node {label:?}: lastModified mismatch: locked {}, commit has {}",
            last_modified.unwrap_or_default(),
            commit.time
        )));
    }
    let (nar, entries) = tree::nar(
        objects,
        &commit.tree,
        tree::Limits {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        },
    )
    .map_err(fail)?;
    // Git object IDs already authenticate an unpinned tree.
    let computed;
    let nar_hash = match nar_hash {
        Some(hash) => hash,
        None => {
            computed = mise_pkg_store::source::nar_hash(&nar);
            &computed
        }
    };
    let archive = limits.verify_nar(nar, nar_hash).map_err(|err| {
        BuildError::Invalid(format!("source node {label:?} locked to {nar_hash}: {err}"))
    })?;
    let entries = archive.entries().max(entries);
    Ok((archive, entries, commit.time))
}

// Read one response with a byte limit.
fn transfer<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    request: &Request<'_>,
    max: usize,
    label: &str,
) -> Result<Vec<u8>, BuildError> {
    let mut bytes = Vec::new();
    send(request)
        .and_then(|r| r.take(max as u64 + 1).read_to_end(&mut bytes))
        .map_err(|source| BuildError::Fetch {
            url: request.url.to_owned(),
            source,
        })?;
    if bytes.len() > max {
        return Err(BuildError::Invalid(format!(
            "source node {label:?}: git response exceeds the remaining budget"
        )));
    }
    Ok(bytes)
}

// Accept the v2 advertisement with or without the smart HTTP service
// preamble, as Git's own client does.
fn capabilities(advertisement: &[u8]) -> io::Result<Capabilities> {
    let mut reader = Reader::new(advertisement);
    let mut first = reader.line()?;
    if first == Some(b"# service=git-upload-pack") {
        // Optional metadata lines end at a flush.
        while reader.line()?.is_some() {}
        first = reader.line()?;
    }
    match first {
        Some(b"version 2") => {}
        Some(b"version 1") => {
            return Err(unsupported(
                "git server does not support protocol version 2",
            ));
        }
        Some(line) if line.len() >= 40 && tree::hex_id(&line[..40]).is_some() => {
            return Err(unsupported(
                "git server does not support protocol version 2",
            ));
        }
        _ => return Err(invalid("not a git smart HTTP advertisement")),
    }
    let mut fetch = None;
    let mut object_format = false;
    while let Some(line) = reader.line()? {
        let (key, value) = match line.iter().position(|&b| b == b'=') {
            Some(eq) => (&line[..eq], Some(&line[eq + 1..])),
            None => (line, None),
        };
        match key {
            b"fetch" => fetch = Some(value.unwrap_or_default()),
            b"object-format" => {
                if value != Some(b"sha1") {
                    return Err(unsupported("git object format other than SHA-1"));
                }
                object_format = true;
            }
            _ => {}
        }
    }
    let Some(features) = fetch else {
        return Err(unsupported("git server does not offer the fetch command"));
    };
    let has = |name: &[u8]| features.split(|&b| b == b' ').any(|f| f == name);
    Ok(Capabilities {
        shallow: has(b"shallow"),
        filter: has(b"filter"),
        object_format,
    })
}

fn request(caps: &Capabilities, rev: &Oid, fetch: Fetch) -> Vec<u8> {
    let mut body = Vec::new();
    pkt::write_line(&mut body, "command=fetch");
    if caps.object_format {
        pkt::write_line(&mut body, "object-format=sha1");
    }
    pkt::write_delim(&mut body);
    // No thin-pack: every delta base must be in the pack.
    pkt::write_line(&mut body, "no-progress");
    pkt::write_line(&mut body, "ofs-delta");
    if fetch.deepen {
        pkt::write_line(&mut body, "deepen 1");
    }
    if fetch.filter_trees {
        pkt::write_line(&mut body, "filter tree:0");
    }
    pkt::write_line(&mut body, &format!("want {}", hex::encode(rev)));
    pkt::write_line(&mut body, "done");
    pkt::write_flush(&mut body);
    body
}

// Skip the sections before `packfile`, then demultiplex side band 1.
fn packfile(response: &[u8]) -> io::Result<Vec<u8>> {
    let mut reader = Reader::new(response);
    loop {
        let Some(section) = reader.line()? else {
            return Err(invalid("git response has no packfile"));
        };
        if section == b"packfile" {
            break;
        }
        // acknowledgments, shallow-info and wanted-refs end at a delimiter.
        loop {
            match reader.next()? {
                Packet::Delim => break,
                Packet::Data(data) => {
                    pkt::text(data)?;
                }
                _ => return Err(invalid("git response has no packfile")),
            }
        }
    }
    let mut pack = Vec::new();
    loop {
        match reader.next()? {
            Packet::Flush => break,
            Packet::Data([1, data @ ..]) => pack.extend_from_slice(data),
            Packet::Data([2, ..]) => {}
            Packet::Data([3, message @ ..]) => return Err(pkt::server_error(message)),
            _ => return Err(invalid("invalid git side-band packet")),
        }
    }
    if !reader.is_empty() {
        return Err(invalid("trailing data after git packfile"));
    }
    Ok(pack)
}

// Commits reachable from `rev`, including itself, as Nix counts revCount.
fn rev_count(objects: &Objects, rev: Oid) -> io::Result<u64> {
    let mut seen = HashSet::from([rev]);
    let mut queue = vec![rev];
    while let Some(id) = queue.pop() {
        let commit = match objects.get(&id) {
            Some((Kind::Commit, data)) => tree::commit(data)?,
            _ => return Err(invalid("git history is incomplete")),
        };
        for parent in commit.parents {
            if seen.insert(parent) {
                queue.push(parent);
            }
        }
    }
    Ok(seen.len() as u64)
}

#[cfg(test)]
pub(super) mod tests;
